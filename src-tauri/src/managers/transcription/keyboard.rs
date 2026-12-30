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

fn prefer_detected(scores: &Identified, primary_ok: bool) -> bool {
    let Some((_, top)) = scores.candidates.first() else {
        return false;
    };
    // A softmax restricted to three choices can look certain even when the
    // detector puts almost all probability outside them. Keep a usable layout
    // on weak evidence, but allow an overwhelming lead even on accented speech.
    top.is_finite() && (!primary_ok || (*top >= 0.8 && scores.allowed_mass >= 0.05) || *top >= 0.99)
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
    short: bool,
) -> Vec<&'a String> {
    let first = &languages[0];
    if !short && valid && ranked.first().is_none_or(|top| *top == first) {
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
        let speech = if short && speech.len() < 8000 {
            audio
        } else {
            &speech
        };
        if speech.len() < 8000 {
            return vec![];
        }
        match self.language_detector.identify(&path, speech, &labels) {
            Ok(scores)
                if prefer_detected(&scores, valid)
                    || (short
                        && speech.len() != audio.len()
                        && self
                            .language_detector
                            .identify(&path, audio, &labels)
                            .is_ok_and(|full| agrees_on_short_clip(&scores, &full))) =>
            {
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
            Err(e) => {
                warn!("Keyboard language detection failed: {e}");
                vec![]
            }
            _ => vec![],
        }
    }

    pub(super) fn keyboard_batch(&self, audio: &[f32], languages: &[String]) -> Result<RunOutcome> {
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
        let ranked = self.speech_order(&batch.settings, audio, &languages, valid);
        let preferred = ranked.first().copied().unwrap_or(first);
        let primary_matches = valid && matches_hint(&primary.text, first);
        let order = retry_order(&languages, ranked, primary_matches, short);
        let mut best = None;
        for code in order {
            let retry = decode(code, LanguageSource::Detected)?;
            if !usable(&retry.text, &languages) || !matches_hint(&retry.text, code) {
                continue;
            }
            // If the detector's first choice fails validation, continue to
            // the remaining language. Keep the keyboard on inconclusive audio.
            if code == preferred || (best.is_none() && (!primary_matches || preferred != first)) {
                best = Some((code, retry));
                if !short {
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
        assert!(!prefer_detected(&scores(0.94, 0.001), true));
        assert!(prefer_detected(&scores(0.52, 0.7), false));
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
