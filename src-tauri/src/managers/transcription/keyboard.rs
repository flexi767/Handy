//! Keyboard-first dictation for models such as Canary that require a language.
//! A fluent first pass may be a translation, so check the audio before decoding
//! even if a keyboard-forced transcript would read well.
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

/// Tail confirmation bar: still rejects conflicting or weak tails (such as
/// 0.5817 on a German-translated English clip) while tolerating mild drops from
/// code-switched tech terms or softer endings in EN/DE/BG sentences.
fn tail_supports_layout(tail: &Identified, layout: &str) -> bool {
    tail.allowed_mass >= 0.05
        && tail.candidates.first().is_some_and(|(top_label, top_p)| {
            top_label == layout && top_p.is_finite() && *top_p >= 0.70
        })
}

// A voice filter can lose most of a quiet sentence. Only pay for
// another detection pass if the first window did not settle the language.
fn sentence_scores(
    speech: Identified,
    full_audio: impl FnOnce() -> Option<Identified>,
) -> (Option<Identified>, Identified) {
    if strong_evidence(&speech) {
        (Some(speech.clone()), speech)
    } else if let Some(full) = full_audio() {
        if strong_evidence(&full) {
            (Some(full.clone()), full)
        } else {
            let best = if full.allowed_mass >= speech.allowed_mass {
                full
            } else {
                speech
            };
            (None, best)
        }
    } else {
        (None, speech)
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
    // Skip redundant near-identical tail passes when the recording barely
    // exceeds the opening window (over 75% overlap).
    if audio.len() <= window + window / 4
        || scores
            .candidates
            .first()
            .is_none_or(|(code, _)| code != layout)
    {
        return true;
    }
    identify(&audio[audio.len() - window..]).is_some_and(|tail| tail_supports_layout(&tail, layout))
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

/// Build the ordered list of languages to decode when audio evidence was
/// inconclusive and the overlay chooser may be presented. Prunes clearly
/// ruled-out languages (`p < 0.08`) whenever ECAPA had non-trivial mass
/// (`>= 0.02`), always keeping at least the top two candidates.
fn uncertain_decode_order<'a>(
    languages: &'a [String],
    scores: Option<&Identified>,
    labels: &[String],
) -> Vec<&'a String> {
    let Some(scores) = scores.filter(|s| s.allowed_mass >= 0.02 && !s.candidates.is_empty()) else {
        return languages.iter().collect();
    };
    let mut ranked: Vec<(&'a String, f32)> = scores
        .candidates
        .iter()
        .filter_map(|(label, p)| {
            labels
                .iter()
                .position(|l| l == label)
                .map(|i| (&languages[i], *p))
        })
        .collect();
    if ranked.is_empty() {
        return languages.iter().collect();
    }
    let mut chosen: Vec<&'a String> = Vec::with_capacity(ranked.len());
    for (idx, (code, p)) in ranked.drain(..).enumerate() {
        if idx < 2 || p >= 0.08 {
            chosen.push(code);
        }
    }
    chosen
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

struct SpeechAssessment<'a> {
    /// Non-empty when audio evidence settled the language.
    ranked: Vec<&'a String>,
    /// Candidate decode order when audio was inconclusive (pruned by ECAPA
    /// scores when available).
    uncertain_order: Vec<&'a String>,
}

struct ResolvedDecodes {
    selected: Option<(String, RunOutcome)>,
    choices: Vec<Choice>,
}

/// Core detect-first decode coordinator, factored out so unit tests can verify
/// exact Canary decode counts and chooser choices without loading a real model.
fn resolve_keyboard_decodes<F>(
    languages: &[String],
    ranked: &[&String],
    uncertain_order: &[&String],
    allow_choices: bool,
    mut decode: F,
) -> Result<ResolvedDecodes>
where
    F: FnMut(&str, LanguageSource) -> Result<(RunOutcome, String)>,
{
    let first = &languages[0];
    let mut choices = Vec::new();

    if !ranked.is_empty() {
        // Confident audio detection: decode the winning language FIRST (1 decode
        // in the common matched AND mismatched cases), falling back only if it
        // fails validation.
        let mut order: Vec<&String> = ranked.to_vec();
        for code in languages {
            if !order.contains(&code) {
                order.push(code);
            }
        }
        let mut first_outcome = None;
        for (idx, code) in order.into_iter().enumerate() {
            let source = if code == first {
                LanguageSource::Selected
            } else {
                LanguageSource::Detected
            };
            let (outcome, finished) = decode(code, source)?;
            let ok = usable(&finished, languages) && matches_hint(&finished, code);
            if ok {
                if code != first {
                    info!("Keyboard language {first} changed to {code} after checking speech");
                }
                return Ok(ResolvedDecodes {
                    selected: Some((code.clone(), outcome)),
                    choices,
                });
            }
            if idx == 0 {
                first_outcome = Some((code.clone(), outcome));
            }
        }
        // None validated: return cleared first outcome so caller suppresses paste.
        if let Some((code, mut outcome)) = first_outcome {
            outcome.text.clear();
            return Ok(ResolvedDecodes {
                selected: Some((code, outcome)),
                choices,
            });
        }
        return Ok(ResolvedDecodes {
            selected: None,
            choices,
        });
    }

    if allow_choices {
        // Inconclusive clip (<= 30 s): compare only plausible candidates and
        // collect distinct valid transcripts for the keyboard-selectable chooser.
        let order: Vec<&String> = if uncertain_order.is_empty() {
            languages.iter().collect()
        } else {
            uncertain_order.to_vec()
        };
        let mut best: Option<(String, RunOutcome)> = None;
        for code in order {
            let source = if code == first {
                LanguageSource::Selected
            } else {
                LanguageSource::Detected
            };
            let (outcome, finished) = decode(code, source)?;
            if !usable(&finished, languages) || !matches_hint(&finished, code) {
                continue;
            }
            add_choice(&mut choices, code, finished);
            if best.is_none() {
                best = Some((code.clone(), outcome));
            }
        }
        return Ok(ResolvedDecodes {
            selected: best,
            choices,
        });
    }

    // Long clip (> 30 s) with inconclusive audio: retain original layout-first
    // automatic policy, falling back only if the active layout fails validation.
    let mut first_outcome = None;
    for (idx, code) in languages.iter().enumerate() {
        let source = if idx == 0 {
            LanguageSource::Selected
        } else {
            LanguageSource::Detected
        };
        let (outcome, finished) = decode(code, source)?;
        if usable(&finished, languages) && matches_hint(&finished, code) {
            if idx > 0 {
                info!("Keyboard language {first} changed to {code} after checking speech");
            }
            return Ok(ResolvedDecodes {
                selected: Some((code.clone(), outcome)),
                choices,
            });
        }
        if idx == 0 {
            first_outcome = Some((code.clone(), outcome));
        }
    }
    if let Some((code, mut outcome)) = first_outcome {
        outcome.text.clear();
        return Ok(ResolvedDecodes {
            selected: Some((code, outcome)),
            choices,
        });
    }
    Ok(ResolvedDecodes {
        selected: None,
        choices,
    })
}

fn format_scores(scores: &Identified) -> String {
    let list = scores
        .candidates
        .iter()
        .map(|(label, p)| format!("{label}={:.1}%", p * 100.0))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{list}; mass={:.2}%, {}ms",
        scores.allowed_mass * 100.0,
        scores.elapsed.as_millis()
    )
}

impl TranscriptionManager {
    fn speech_order<'a>(
        &self,
        settings: &AppSettings,
        audio: &[f32],
        languages: &'a [String],
        already_vad_filtered: bool,
    ) -> SpeechAssessment<'a> {
        let fallback = SpeechAssessment {
            ranked: vec![],
            uncertain_order: languages.iter().collect(),
        };
        if languages.len() < 2 {
            self.cancel_keyboard_lid_probe();
            return fallback;
        }
        let (Some(path), Some(detector)) = (
            self.model_manager.language_detector_path(),
            crate::catalog::LANGUAGE_DETECTOR.as_ref(),
        ) else {
            self.cancel_keyboard_lid_probe();
            return fallback;
        };
        let labels: Vec<_> = languages
            .iter()
            .filter_map(|l| detector_label(&detector.labels, l))
            .collect();
        if labels.len() != languages.len() {
            self.cancel_keyboard_lid_probe();
            return fallback;
        }
        let window = settings.language_detection_window_samples();
        let speculative = if already_vad_filtered && audio.len() >= window {
            self.take_keyboard_lid_probe(languages, window)
        } else {
            self.cancel_keyboard_lid_probe();
            None
        };

        let short = audio.len() <= 3 * 16_000;
        let speech_buf: Vec<f32>;
        let speech: &[f32] = if already_vad_filtered {
            // CaptureSink already ran SmoothedVad over `audio`; avoid a second
            // Silero load and double-VAD pass that clips quiet/short speech.
            &audio[..audio.len().min(window)]
        } else {
            speech_buf = self.detection_speech(settings, audio);
            if audio.len() <= MAX_CHOICE_SAMPLES && speech_buf.len() < 8000 {
                audio
            } else {
                &speech_buf
            }
        };
        if speech.len() < 8000 {
            return fallback;
        }
        let identify = |clip: &[f32]| {
            self.language_detector
                .identify(&path, clip, &labels)
                .map_err(|e| {
                    warn!("Keyboard language detection failed: {e}");
                })
                .ok()
        };
        let Some(mut scores) = speculative.or_else(|| identify(speech)) else {
            return fallback;
        };
        debug!("Keyboard LID head: {}", format_scores(&scores));
        if !short && audio.len() <= MAX_CHOICE_SAMPLES {
            let (chosen, best_seen) = sentence_scores(scores, || {
                if speech.len() == audio.len() {
                    None
                } else {
                    let full = identify(audio);
                    if let Some(ref f) = full {
                        debug!("Keyboard LID full: {}", format_scores(f));
                    }
                    full
                }
            });
            let Some(chosen) = chosen else {
                return SpeechAssessment {
                    ranked: vec![],
                    uncertain_order: uncertain_decode_order(languages, Some(&best_seen), &labels),
                };
            };
            let mut tail_scores = None;
            if !layout_confirmed(&chosen, &labels[0], audio, window, |tail| {
                let res = identify(tail);
                if let Some(ref t) = res {
                    debug!("Keyboard LID tail: {}", format_scores(t));
                }
                tail_scores = res.clone();
                res
            }) {
                info!("Keyboard language not confirmed by the end of the recording; comparing alternatives");
                return SpeechAssessment {
                    ranked: vec![],
                    // Tail disagreed with the opening layout: compare plausible
                    // candidates from the tail (all languages if tail mass is weak).
                    uncertain_order: uncertain_decode_order(
                        languages,
                        tail_scores.as_ref(),
                        &labels,
                    ),
                };
            }
            scores = chosen;
        } else if short {
            let mut confident = prefer_detected(&scores, true);
            let mut best_seen = scores.clone();
            if !confident && speech.len() != audio.len() {
                if let Some(full) = identify(audio) {
                    debug!("Keyboard LID short-full: {}", format_scores(&full));
                    if agrees_on_short_clip(&scores, &full) || prefer_detected(&full, true) {
                        confident = true;
                        scores = full.clone();
                    }
                    if full.allowed_mass >= best_seen.allowed_mass {
                        best_seen = full;
                    }
                }
            }
            if !confident {
                return SpeechAssessment {
                    ranked: vec![],
                    uncertain_order: uncertain_decode_order(languages, Some(&best_seen), &labels),
                };
            }
        } else if !prefer_detected(&scores, true) {
            return fallback;
        }
        let ranked = scores
            .candidates
            .iter()
            .filter_map(|(label, _)| {
                labels
                    .iter()
                    .position(|l| l == label)
                    .map(|i| &languages[i])
            })
            .collect();
        SpeechAssessment {
            ranked,
            uncertain_order: languages.iter().collect(),
        }
    }

    pub(super) fn keyboard_batch(
        &self,
        audio: &[f32],
        languages: &[String],
        already_vad_filtered: bool,
        choices: &mut Vec<Choice>,
    ) -> Result<RunOutcome> {
        let mark = self.engine.cancel_mark();
        let (info, mut settings, active_model) = self.loaded_batch_state()?;
        let languages = allowed_languages(languages, &[], &info.capabilities.languages);
        let first = languages
            .first()
            .ok_or_else(|| anyhow::anyhow!("No supported keyboard language"))?
            .clone();
        settings.translate_to_english = false;

        // Detect speech language BEFORE the first Canary decode so mismatched
        // keyboards and confident short clips pay for 1 Canary run, not 2–3.
        let assessment = self.speech_order(&settings, audio, &languages, already_vad_filtered);
        let allow_choices = audio.len() <= MAX_CHOICE_SAMPLES;

        let ResolvedDecodes {
            selected,
            choices: produced_choices,
        } = resolve_keyboard_decodes(
            &languages,
            &assessment.ranked,
            &assessment.uncertain_order,
            allow_choices,
            |code, source| {
                let setup = run_setup(
                    &info,
                    &settings,
                    LanguageDecision {
                        language: Some(code.to_owned()),
                        source,
                    },
                );
                anyhow::ensure!(
                    setup.applied_language_hint.is_some(),
                    "Keyboard language unavailable"
                );
                let outcome = self.transcribe_cpp(
                    mark,
                    BatchContext {
                        setup,
                        info: info.clone(),
                        settings: settings.clone(),
                        active_model: active_model.clone(),
                    },
                    audio.to_vec(),
                )?;
                let finished = finish_text(outcome.clone(), &settings);
                Ok((outcome, finished))
            },
        )?;
        choices.extend(produced_choices);

        if let Some((_, outcome)) = selected {
            return Ok(outcome);
        }

        // All candidates failed validation (or produced empty text): return an
        // empty RunOutcome anchored to the active layout so nothing is pasted.
        let setup = run_setup(
            &info,
            &settings,
            LanguageDecision {
                language: Some(first),
                source: LanguageSource::Selected,
            },
        );
        Ok(RunOutcome {
            setup,
            text: String::new(),
            model_detected_language: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn codes(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    fn identified(code: &str, p: f32, mass: f32) -> Identified {
        Identified {
            candidates: vec![(code.into(), p)],
            allowed_mass: mass,
            elapsed: Duration::ZERO,
        }
    }

    fn dummy_outcome(lang: &str, text: &str) -> RunOutcome {
        RunOutcome {
            setup: RunSetup {
                run_options: RunOptions::default(),
                language: LanguageDecision {
                    language: Some(lang.to_string()),
                    source: LanguageSource::Selected,
                },
                languages: codes(&["de", "bg", "en"]),
                applied_language_hint: Some(lang.to_string()),
                output_was_translated: false,
            },
            text: text.to_string(),
            model_detected_language: None,
        }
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
        assert!(prefer_detected(&identified("de", 0.94, 0.6), true));
        assert!(!prefer_detected(&identified("de", 0.52, 0.7), true));
        // German led narrowly on a short English dictation.
        assert!(!prefer_detected(&identified("de", 0.50654, 0.03268), true));
        assert!(!prefer_detected(&identified("de", 0.94, 0.001), true));
        assert!(prefer_detected(&identified("de", 0.52, 0.7), false));
    }

    #[test]
    fn quiet_sentences_need_absolute_support_before_auto_paste() {
        // One English clip looked German after trimming and English on full audio.
        let (recovered, _) = sentence_scores(identified("de", 0.51407, 0.08003), || {
            Some(identified("en", 0.97016, 0.77442))
        });
        assert_eq!(recovered.unwrap().candidates[0].0, "en");
        let (confident, _) = sentence_scores(identified("de", 0.92, 0.8), || {
            panic!("unnecessary full pass")
        });
        assert_eq!(confident.unwrap().candidates[0].0, "de");
        // A second English clip ranked Bulgarian first with almost no support
        // among the full set of detector languages. Neither pass is safe.
        let (uncertain, _) = sentence_scores(identified("bg", 0.98128, 0.00499), || {
            Some(identified("bg", 0.99542, 0.03245))
        });
        assert!(uncertain.is_none());
    }

    #[test]
    fn a_confident_keyboard_translation_needs_support_from_the_end() {
        let audio = [0., 1., 2., 3., 4., 5., 6., 7.];
        // An English dictation with a German layout. Both the first five
        // seconds and the full recording looked convincingly German.
        for result in [
            identified("de", 0.9989, 0.787),
            identified("de", 0.9845, 0.5404),
        ] {
            let confirmed = layout_confirmed(&result, "de", &audio, 5, |tail| {
                assert_eq!(tail, &audio[3..]);
                Some(identified("de", 0.5817, 0.1774))
            });
            assert!(!confirmed);
            assert!(!layout_confirmed(&result, "de", &audio, 5, |_| {
                Some(identified("en", 0.97, 0.8))
            }));
            assert!(!layout_confirmed(&result, "de", &audio, 5, |_| {
                Some(identified("de", 0.99, 0.002))
            }));
            assert!(!layout_confirmed(&result, "de", &audio, 5, |_| None));
            assert!(layout_confirmed(&result, "de", &audio, 5, |_| {
                Some(identified("de", 0.94, 0.6))
            }));
            // Mild drop from code-switched ending still confirms above 0.70.
            assert!(layout_confirmed(&result, "de", &audio, 5, |_| {
                Some(identified("de", 0.74, 0.45))
            }));
            // Clips barely longer than the window skip the overlapping tail check.
            assert!(layout_confirmed(&result, "de", &audio[..6], 5, |_| {
                panic!("overlapping window")
            }));
            assert!(layout_confirmed(&result, "en", &audio, 5, |_| {
                panic!("speech already overrode the layout")
            }));
        }
    }

    #[test]
    fn detect_first_runs_exactly_one_decode_when_confident() {
        let langs = codes(&["de", "bg", "en"]);
        let calls = RefCell::new(Vec::new());
        let ranked = vec![&langs[2], &langs[0], &langs[1]]; // ECAPA strongly says EN on DE layout
        let ResolvedDecodes { selected, choices } =
            resolve_keyboard_decodes(&langs, &ranked, &[], true, |code, _src| {
                calls.borrow_mut().push(code.to_string());
                let text = "This is an English sentence.";
                Ok((dummy_outcome(code, text), text.to_string()))
            })
            .unwrap();
        assert_eq!(*calls.borrow(), vec!["en"]);
        assert_eq!(selected.unwrap().0, "en");
        assert!(choices.is_empty());
    }

    #[test]
    fn detect_first_falls_back_when_top_candidate_fails_validation() {
        let langs = codes(&["de", "bg", "en"]);
        let calls = RefCell::new(Vec::new());
        let ranked = vec![&langs[1], &langs[2], &langs[0]];
        let ResolvedDecodes { selected, choices } =
            resolve_keyboard_decodes(&langs, &ranked, &[], true, |code, _src| {
                calls.borrow_mut().push(code.to_string());
                let text = match code {
                    "bg" => "Привет мир, это русский язык",
                    "en" => "This is clearly an English sentence.",
                    _ => unreachable!("should stop once en validates"),
                };
                Ok((dummy_outcome(code, text), text.to_string()))
            })
            .unwrap();
        assert_eq!(*calls.borrow(), vec!["bg", "en"]);
        assert_eq!(selected.unwrap().0, "en");
        assert!(choices.is_empty());
    }

    #[test]
    fn uncertain_prunes_ruled_out_candidates_before_decoding() {
        let langs = codes(&["de", "bg", "en"]);
        let scores = Identified {
            candidates: vec![
                ("en".into(), 0.64),
                ("de".into(), 0.34),
                ("bg".into(), 0.02),
            ],
            allowed_mass: 0.40,
            elapsed: Duration::ZERO,
        };
        let order = uncertain_decode_order(&langs, Some(&scores), &langs);
        assert_eq!(order, vec![&langs[2], &langs[0]]);

        // Weak mass (< 0.02) keeps all candidates.
        let weak = Identified {
            allowed_mass: 0.01,
            ..scores
        };
        assert_eq!(
            uncertain_decode_order(&langs, Some(&weak), &langs),
            vec![&langs[0], &langs[1], &langs[2]]
        );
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
