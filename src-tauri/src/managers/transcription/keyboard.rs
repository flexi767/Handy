//! Keyboard-first dictation for models such as Canary that require a language.
//! A fluent first pass may be a translation, so check the audio even if it reads well.
use super::*;
use crate::keyboard_language::{enabled_keyboard_languages_on_main, FOLLOW_KEYBOARD_LANGUAGE};
use crate::language_detection::{policy::detector_label, Identified};
use crate::managers::model::{supported_code, ModelInfo};

/// Freeze the active layout before starting capture. An absent snapshot preserves
/// the existing live, explicit-language and native-auto paths.
pub(crate) fn snapshot(settings: &AppSettings, model: Option<&ModelInfo>) -> Option<Vec<String>> {
    let model = model?;
    if settings.selected_language != FOLLOW_KEYBOARD_LANGUAGE
        || settings.translate_to_english
        || model.supports_streaming
        || model.supports_language_detection
        || !model.supports_language_selection
        || model.supported_languages.len() < 2
    {
        return None;
    }
    let keyboards = enabled_keyboard_languages_on_main();
    Some(allowed_languages(
        if keyboards.is_empty() {
            &settings.spoken_languages
        } else {
            &keyboards
        },
        &settings.spoken_languages,
        &model.supported_languages,
    ))
}

fn allowed_languages(keyboards: &[String], spoken: &[String], supported: &[String]) -> Vec<String> {
    keyboards
        .iter()
        .filter(|k| spoken.is_empty() || supported_code(k, spoken).is_some())
        .filter_map(|k| supported_code(k, supported).cloned())
        .collect()
}

// Keep whole-recording detection and extra decodes bounded for long files.
const MAX_CHOICE_SAMPLES: usize = 30 * 16_000;

fn strong_evidence(scores: &Identified) -> bool {
    scores.allowed_mass >= 0.05
        && scores
            .candidates
            .first()
            .is_some_and(|(_, p)| p.is_finite() && *p >= 0.8)
}

// A voice filter can lose most of a quiet sentence. Only pay for
// another detection pass if the first window did not settle the language.
fn sentence_scores(
    speech: Identified,
    full_audio: impl FnOnce() -> Option<Identified>,
) -> Option<Identified> {
    if strong_evidence(&speech) {
        Some(speech)
    } else {
        full_audio().filter(strong_evidence)
    }
}

// Canary can translate a whole sentence into the keyboard language even
// when the detector confidently misidentifies its opening. The full clip
// also includes that opening, so check the ending separately before
// accepting the layout. Never switch languages on the ending alone.
fn layout_confirmed(
    scores: &Identified,
    layout: &str,
    audio: &[f32],
    window: usize,
    identify: impl FnOnce(&[f32]) -> Option<Identified>,
) -> bool {
    if audio.len() <= window
        || scores
            .candidates
            .first()
            .is_none_or(|(code, _)| code != layout)
    {
        return true;
    }
    identify(&audio[audio.len() - window..])
        .is_some_and(|tail| strong_evidence(&tail) && tail.candidates[0].0 == layout)
}

fn prefer_detected(scores: &Identified, primary_ok: bool) -> bool {
    let Some((_, top)) = scores.candidates.first() else {
        return false;
    };
    // A softmax restricted to three choices can look certain even when the
    // detector puts almost all probability outside them. Keep a usable layout
    // on weak evidence, but allow an overwhelming lead even on accented speech.
    top.is_finite() && (!primary_ok || strong_evidence(scores) || *top >= 0.99)
}

pub(crate) fn usable(text: &str, languages: &[String]) -> bool {
    if languages.is_empty() || text.trim().is_empty() {
        return false;
    }
    if languages
        .iter()
        .all(|l| matches!(l.as_str(), "en" | "bg" | "de"))
    {
        for c in text.chars().filter(|c| c.is_alphabetic()) {
            match script_of_char(c) {
                Some(Script::Latin) if languages.iter().any(|l| l == "de" || l == "en") => (),
                Some(Script::Cyrillic)
                    if languages.iter().any(|l| l == "bg")
                        && matches!(c, 'А'..='Я'|'а'..='я'|'Ѝ'|'ѝ')
                        && !matches!(c, 'Ы' | 'ы' | 'Э' | 'э') =>
                {
                    ()
                }
                _ => return false,
            }
        }
    }
    !crate::language_validator::transcript_conflicts_with_candidates(text, languages)
}

// A short command can lose most of its distinguishing sounds at VAD boundaries.
// Trust a weak-mass result only if the untrimmed clip independently ranks the
// same language first. Both distributions are restricted to the same labels.
fn agrees_on_short_clip(trimmed: &Identified, full: &Identified) -> bool {
    matches!((trimmed.candidates.first(), full.candidates.first()),
        (Some((a, p)), Some((b, q))) if a == b && *p >= 0.8 && *q >= 0.8)
}

fn retry_order<'a>(
    languages: &'a [String],
    mut ranked: Vec<&'a String>,
    valid: bool,
    compare_all: bool,
) -> Vec<&'a String> {
    let first = &languages[0];
    if !compare_all && valid && ranked.first().is_none_or(|top| *top == first) {
        return vec![];
    }
    ranked.retain(|l| *l != first);
    for code in &languages[1..] {
        if !ranked.contains(&code) {
            ranked.push(code);
        }
    }
    ranked
}

fn matches_hint(text: &str, code: &String) -> bool {
    !crate::language_validator::transcript_conflicts_with_candidates(
        text,
        std::slice::from_ref(code),
    )
}

#[derive(Clone, serde::Serialize)]
pub(crate) struct Choice {
    pub code: String,
    pub text: String,
}

// Case and punctuation differences alone do not warrant interrupting dictation.
fn add_choice(choices: &mut Vec<Choice>, code: &String, text: String) {
    let normalize = |s: &str| {
        s.split_whitespace()
            .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let key = normalize(&text);
    if !key.is_empty()
        && usable(&text, std::slice::from_ref(code))
        && !choices.iter().any(|other| normalize(&other.text) == key)
    {
        choices.push(Choice {
            code: code.clone(),
            text,
        });
    }
}

impl TranscriptionManager {
    fn speech_order<'a>(
        &self,
        settings: &AppSettings,
        audio: &[f32],
        languages: &'a [String],
        valid: bool,
    ) -> Vec<&'a String> {
        if languages.len() < 2 {
            return vec![];
        }
        let (Some(path), Some(detector)) = (
            self.model_manager.language_detector_path(),
            crate::catalog::LANGUAGE_DETECTOR.as_ref(),
        ) else {
            return vec![];
        };
        let labels: Vec<_> = languages
            .iter()
            .filter_map(|l| detector_label(&detector.labels, l))
            .collect();
        if labels.len() != languages.len() {
            return vec![];
        }
        let speech = self.detection_speech(settings, audio);
        let short = audio.len() <= 3 * 16_000;
        let speech = if audio.len() <= MAX_CHOICE_SAMPLES && speech.len() < 8000 {
            audio
        } else {
            &speech
        };
        if speech.len() < 8000 {
            return vec![];
        }
        let identify = |clip: &[f32]| {
            self.language_detector
                .identify(&path, clip, &labels)
                .map_err(|e| {
                    warn!("Keyboard language detection failed: {e}");
                })
                .ok()
        };
        let Some(mut scores) = identify(speech) else {
            return vec![];
        };
        if !short && audio.len() <= MAX_CHOICE_SAMPLES {
            let Some(chosen) = sentence_scores(scores, || {
                if speech.len() == audio.len() {
                    None
                } else {
                    identify(audio)
                }
            }) else {
                return vec![];
            };
            if !layout_confirmed(
                &chosen,
                &labels[0],
                audio,
                settings.language_detection_window_samples(),
                identify,
            ) {
                info!("Keyboard language not confirmed by the end of the recording; comparing alternatives");
                return vec![];
            }
            scores = chosen;
        } else if !(prefer_detected(&scores, valid)
            || (short
                && speech.len() != audio.len()
                && identify(audio).is_some_and(|full| agrees_on_short_clip(&scores, &full))))
        {
            return vec![];
        }
        scores
            .candidates
            .iter()
            .filter_map(|(label, _)| {
                labels
                    .iter()
                    .position(|l| l == label)
                    .map(|i| &languages[i])
            })
            .collect()
    }

    pub(super) fn keyboard_batch(
        &self,
        audio: &[f32],
        languages: &[String],
        choices: &mut Vec<Choice>,
    ) -> Result<RunOutcome> {
        let mark = self.engine.cancel_mark();
        let mut batch = self.batch_context(audio)?;
        let languages = allowed_languages(languages, &[], &batch.info.capabilities.languages);
        let first = languages
            .first()
            .ok_or_else(|| anyhow::anyhow!("No supported keyboard language"))?;
        batch.settings.translate_to_english = false;
        let decode = |code: &str, source| {
            let setup = run_setup(
                &batch.info,
                &batch.settings,
                LanguageDecision {
                    language: Some(code.to_owned()),
                    source,
                },
            );
            anyhow::ensure!(
                setup.applied_language_hint.is_some(),
                "Keyboard language unavailable"
            );
            self.transcribe_cpp(
                mark,
                BatchContext {
                    setup,
                    info: batch.info.clone(),
                    settings: batch.settings.clone(),
                    active_model: batch.active_model.clone(),
                },
                audio.to_vec(),
            )
        };
        let mut primary = decode(first, LanguageSource::Selected)?;
        let valid = usable(&primary.text, &languages);
        let short = audio.len() <= 3 * 16_000;
        // Even an invalid first pass does not make weak audio evidence reliable.
        let ranked = self.speech_order(&batch.settings, audio, &languages, valid || short);
        let uncertain = audio.len() <= MAX_CHOICE_SAMPLES && ranked.is_empty();
        let compare_all = short || uncertain;
        if uncertain && valid {
            add_choice(
                choices,
                first,
                finish_text(primary.clone(), &batch.settings),
            );
        }
        let preferred = ranked.first().copied().unwrap_or(first);
        let primary_matches = valid && matches_hint(&primary.text, first);
        let order = retry_order(&languages, ranked, primary_matches, compare_all);
        let mut best = None;
        for code in order {
            let retry = decode(code, LanguageSource::Detected)?;
            if !usable(&retry.text, &languages) || !matches_hint(&retry.text, code) {
                continue;
            }
            if uncertain {
                add_choice(choices, code, finish_text(retry.clone(), &batch.settings));
            }
            // If the detector's first choice fails validation, continue to
            // the remaining language. Keep the keyboard on inconclusive audio.
            if code == preferred || (best.is_none() && (!primary_matches || preferred != first)) {
                best = Some((code, retry));
                if !compare_all {
                    break;
                }
            }
        }
        if let Some((code, retry)) = best {
            info!("Keyboard language {first} changed to {code} after checking speech");
            return Ok(retry);
        }
        if !valid {
            primary.text.clear();
        }
        Ok(primary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn codes(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn restrict_to_keyboard_spoken_and_supported_in_layout_order() {
        assert_eq!(
            allowed_languages(
                &codes(&["bg", "it", "de", "en", "el"]),
                &codes(&["en", "bg", "de", "el"]),
                &codes(&["de", "bg", "en", "it"])
            ),
            codes(&["bg", "de", "en"])
        );
    }
    #[test]
    fn strong_audio_can_override_a_fluent_keyboard_translation() {
        let scores = |p, mass| Identified {
            candidates: vec![("de".into(), p)],
            allowed_mass: mass,
            elapsed: Duration::ZERO,
        };
        assert!(prefer_detected(&scores(0.94, 0.6), true));
        assert!(!prefer_detected(&scores(0.52, 0.7), true));
        // German led narrowly on a short English dictation.
        assert!(!prefer_detected(&scores(0.50654, 0.03268), true));
        assert!(!prefer_detected(&scores(0.94, 0.001), true));
        assert!(prefer_detected(&scores(0.52, 0.7), false));
    }
    #[test]
    fn quiet_sentences_need_absolute_support_before_auto_paste() {
        let scores = |code: &str, p, mass| Identified {
            candidates: vec![(code.into(), p)],
            allowed_mass: mass,
            elapsed: Duration::ZERO,
        };
        // One English clip looked German after trimming and English on full audio.
        let recovered = sentence_scores(scores("de", 0.51407, 0.08003), || {
            Some(scores("en", 0.97016, 0.77442))
        })
        .unwrap();
        assert_eq!(recovered.candidates[0].0, "en");
        let confident =
            sentence_scores(scores("de", 0.92, 0.8), || panic!("unnecessary full pass")).unwrap();
        assert_eq!(confident.candidates[0].0, "de");
        // A second English clip ranked Bulgarian first with almost no support
        // among the full set of detector languages. Neither pass is safe.
        let uncertain = sentence_scores(scores("bg", 0.98128, 0.00499), || {
            Some(scores("bg", 0.99542, 0.03245))
        });
        assert!(uncertain.is_none());
        let l = codes(&["de", "bg", "en"]);
        assert_eq!(
            retry_order(&l, vec![], true, uncertain.is_none()),
            vec![&l[1], &l[2]]
        );
    }

    #[test]
    fn a_confident_keyboard_translation_needs_support_from_the_end() {
        let score = |code: &str, p, mass| Identified {
            candidates: vec![(code.into(), p)],
            allowed_mass: mass,
            elapsed: Duration::ZERO,
        };
        let audio = [0., 1., 2., 3., 4., 5., 6., 7.];
        // An English dictation with a German layout. Both the first five
        // seconds and the full recording looked convincingly German.
        for result in [score("de", 0.9989, 0.787), score("de", 0.9845, 0.5404)] {
            let confirmed = layout_confirmed(&result, "de", &audio, 5, |tail| {
                assert_eq!(tail, &audio[3..]);
                Some(score("de", 0.5817, 0.1774))
            });
            assert!(!confirmed);
            assert!(!layout_confirmed(&result, "de", &audio, 5, |_| Some(
                score("en", 0.97, 0.8)
            )));
            assert!(!layout_confirmed(&result, "de", &audio, 5, |_| Some(
                score("de", 0.99, 0.002)
            )));
            assert!(!layout_confirmed(&result, "de", &audio, 5, |_| None));
            assert!(layout_confirmed(&result, "de", &audio, 5, |_| Some(score(
                "de", 0.94, 0.6
            ))));
            assert!(layout_confirmed(&result, "de", &audio[..5], 5, |_| panic!(
                "same window"
            )));
            assert!(layout_confirmed(&result, "en", &audio, 5, |_| panic!(
                "speech already overrode the layout"
            )));
        }
    }

    #[test]
    fn short_commands_compare_both_alternatives_and_long_retries_keep_a_backup() {
        let l = codes(&["de", "bg", "en"]);
        assert_eq!(retry_order(&l, vec![&l[2]], true, true), vec![&l[2], &l[1]]);
        assert_eq!(
            retry_order(&l, vec![&l[2]], true, false),
            vec![&l[2], &l[1]]
        );
        assert_eq!(retry_order(&l, vec![], true, true), vec![&l[1], &l[2]]);
        assert!(retry_order(&l, vec![], true, false).is_empty());
        assert_eq!(retry_order(&l, vec![], false, false).len(), 2);
    }
    #[test]
    fn short_audio_requires_agreement_for_a_weak_override() {
        let scores = |code: &str, p| Identified {
            candidates: vec![(code.into(), p)],
            allowed_mass: 0.002,
            elapsed: Duration::ZERO,
        };
        let clip = scores("bg", 0.82);
        assert!(agrees_on_short_clip(&clip, &scores("bg", 0.87)));
        assert!(!agrees_on_short_clip(&clip, &scores("de", 0.9)));
        assert!(!agrees_on_short_clip(&clip, &scores("bg", 0.55)));
    }
    #[test]
    fn ambiguous_translation_offers_distinct_valid_transcripts() {
        let mut choices = Vec::new();
        add_choice(
            &mut choices,
            &"de".into(),
            "Die letzte Diktatur war wirklich langsam.".into(),
        );
        add_choice(
            &mut choices,
            &"en".into(),
            "The last dictation was really slow.".into(),
        );
        add_choice(
            &mut choices,
            &"bg".into(),
            "Последното диктуване беше наистина бавно.".into(),
        );
        add_choice(
            &mut choices,
            &"en".into(),
            "the last dictation was really slow".into(),
        );
        add_choice(
            &mut choices,
            &"bg".into(),
            "Hello, this is in English.".into(),
        );
        add_choice(&mut choices, &"de".into(), String::new());
        assert_eq!(choices.len(), 3);
        assert_eq!(choices[1].code, "en");
        assert_eq!(choices[1].text, "The last dictation was really slow.");
    }
    #[test]
    fn reject_other_scripts_and_foreign_sentences() {
        let langs = codes(&["en", "de", "bg"]);
        for t in [
            "",
            "세게야",
            "Привет мир, это русский язык",
            "Добрий день",
            "こんにちは",
        ] {
            assert!(!usable(t, &langs), "{t}");
        }
        for t in [
            "Как работи?",
            "Das ist mein Maximum für den Einkauf.",
            "What about the other sessions?",
            "123",
        ] {
            assert!(usable(t, &langs), "{t}");
        }
    }
}
