//! Full-corpus runner: executes every scenario and aggregates the four-pillar
//! scorecard (`SPEC-12` §3) from the recorded pipeline evidence.

use crate::corpus::Corpus;
use crate::driver::{self, ScenarioOutcome, UnitOutcome, UtteranceOutcome};
use crate::metrics;
use crate::scenario::{self, ScenarioFile, ScenarioKind};
use crate::{CorpusSummary, EvalReport, Metrics, ScenarioDetail};
use anyhow::Result;
use serde_json::json;
use std::path::Path;

/// Execute every scenario (sorted by file name) against the verified corpus.
pub async fn run_all(
    root: &Path,
    corpus: &Corpus,
    scenarios_dir: &Path,
    profile: &str,
) -> Result<EvalReport> {
    let scenarios = scenario::load_scenarios(scenarios_dir)?;
    let (_files, scen_files): (Vec<String>, Vec<ScenarioFile>) = scenarios.into_iter().unzip();
    let mut outcomes: Vec<ScenarioOutcome> = Vec::with_capacity(scen_files.len());
    for scen in &scen_files {
        let outcome = driver::run_scenario(scen, corpus, root).await?;
        outcomes.push(outcome);
    }
    let metrics = aggregate_metrics(&outcomes, &scen_files, corpus, profile);
    let details = outcomes.iter().map(scenario_detail).collect::<Vec<_>>();

    Ok(EvalReport {
        schema_version: 1,
        generator: format!("mimir-eval {}", env!("CARGO_PKG_VERSION")),
        profile: profile.to_string(),
        corpus: CorpusSummary {
            corpus_id: corpus.index.corpus_id.clone(),
            digest: corpus.digest.clone(),
            files: corpus.index.files.len(),
            downloaded_bytes: corpus.index.downloaded_bytes,
        },
        metrics,
        scenarios: details,
    })
}

/// Pooled word-level error rate: `sum(levenshtein) / sum(|ref|)`.
fn pooled_wer(items: &[(String, String)]) -> Option<f64> {
    let refs: Vec<Vec<String>> = items
        .iter()
        .map(|(gt, _)| metrics::normalize_words(gt))
        .collect();
    let total_ref: usize = refs.iter().map(|r| r.len()).sum();
    if total_ref == 0 {
        return None;
    }
    let total_err: usize = items
        .iter()
        .zip(refs.iter())
        .map(|((_, hyp), r)| metrics::word_levenshtein(r, &metrics::normalize_words(hyp)))
        .sum();
    Some(total_err as f64 / total_ref as f64)
}

/// Pooled streaming erasure: `sum(erased) / sum(|stable|)` across utterances.
fn pooled_erasure(utterances: &[&UtteranceOutcome]) -> Option<f64> {
    let mut erased = 0usize;
    let mut total = 0usize;
    for u in utterances {
        let (e, t) = metrics::erasure_totals(&u.partials);
        erased += e;
        total += t;
    }
    if total == 0 {
        None
    } else {
        Some(erased as f64 / total as f64)
    }
}

fn aggregate_metrics(
    outcomes: &[ScenarioOutcome],
    scenarios: &[ScenarioFile],
    corpus: &Corpus,
    profile: &str,
) -> Metrics {
    let mut m = Metrics::default();

    let round = |v: Option<f64>| v.map(round4);

    // ---- Pillar 1: Efficiency & Power --------------------------------------
    if let Some(sil) = outcomes
        .iter()
        .find(|o| o.kind == "silence")
        .and_then(|o| o.silence.as_ref())
    {
        m.silence_cpu_us_per_sec = Some(round4(sil.cpu_us_per_sec));
        m.idle_timer_wakeups_per_min = Some(round4(sil.wakeups_per_min));
    }
    if profile == "apple-silicon" {
        m.daemon_idle_rss_mb = driver::process_rss_mb().map(round4);
    }

    let noise_units: Vec<&UnitOutcome> = outcomes
        .iter()
        .filter(|o| o.kind == "noise")
        .flat_map(|o| o.units.iter())
        .collect();
    if !noise_units.is_empty() {
        // `SPEC-12` §3: fraction of ESC-50 non-speech clips whose audio
        // REACHES Stage 3 full STT (post-gate `SttEngine::finalize`
        // invocations) — not pre-gate VAD segment completions, which sit
        // upstream of the W1 earshot cascade and W2 spoken-language gate and
        // therefore cannot measure real leakage.
        let leaked = noise_units
            .iter()
            .filter(|u| u.stage3_stt_reaches > 0)
            .count();
        m.noise_stt_leak_rate = Some(round4(leaked as f64 / noise_units.len() as f64));
    }

    let bleed_units: Vec<&UnitOutcome> = outcomes
        .iter()
        .filter(|o| o.kind == "bleed")
        .flat_map(|o| o.units.iter())
        .collect();
    if !bleed_units.is_empty() {
        let rejected = bleed_units.iter().filter(|u| u.segments == 0).count();
        m.bleed_rejection_rate = Some(round4(rejected as f64 / bleed_units.len() as f64));
    }

    // ---- Pillar 2: Content Accuracy & Stability ----------------------------
    let clean_items: Vec<(String, String)> = outcomes
        .iter()
        .filter(|o| o.kind == "clean_speech")
        .flat_map(|o| {
            o.utterances
                .iter()
                .filter(|u| u.gt.is_some())
                .map(|u| (u.gt.clone().unwrap_or_default(), u.final_text.clone()))
        })
        .collect();
    m.clean_speech_wer = round(pooled_wer(&clean_items));

    let noisy_items: Vec<(String, String)> = outcomes
        .iter()
        .filter(|o| o.kind == "noisy_speech")
        .flat_map(|o| {
            o.utterances
                .iter()
                .filter(|u| u.gt.is_some())
                .map(|u| (u.gt.clone().unwrap_or_default(), u.final_text.clone()))
        })
        .collect();
    m.noisy_10db_wer = round(pooled_wer(&noisy_items));

    // Onset recall: clean-speech utterances with a scripted first word. A
    // captured onset preserves it; VAD clipping or discard loses it.
    let onset_pool: Vec<&UtteranceOutcome> = outcomes
        .iter()
        .filter(|o| o.kind == "clean_speech")
        .flat_map(|o| o.utterances.iter())
        .filter(|u| u.first_word.is_some())
        .collect();
    if !onset_pool.is_empty() {
        let preserved = onset_pool
            .iter()
            .filter(|u| {
                u.outcome == "final"
                    && metrics::normalize_words(&u.final_text)
                        .first()
                        .map(|w| {
                            w == &u
                                .first_word
                                .clone()
                                .unwrap_or_default()
                                .to_ascii_lowercase()
                        })
                        .unwrap_or(false)
            })
            .count();
        m.onset_first_word_recall = Some(round4(preserved as f64 / onset_pool.len() as f64));
    }

    // Hallucinated Finals per hour of ESC-50 noise.
    let noise_hours = corpus.noise_seconds() / 3_600.0;
    let noise_finals: usize = outcomes
        .iter()
        .filter(|o| o.kind == "noise")
        .map(|o| o.utterances.iter().filter(|u| u.outcome == "final").count())
        .sum();
    if noise_hours > 0.0 {
        m.noise_hallucination_fph = Some(round4(noise_finals as f64 / noise_hours));
    }

    // Streaming erasure over clean + noisy speech partials.
    let erasure_pool: Vec<&UtteranceOutcome> = outcomes
        .iter()
        .filter(|o| o.kind == "clean_speech" || o.kind == "noisy_speech")
        .flat_map(|o| o.utterances.iter())
        .filter(|u| !u.partials.is_empty())
        .collect();
    m.streaming_normalized_erasure = round(pooled_erasure(&erasure_pool));

    // ---- Pillar 3: Speaker & Addressing Fidelity ---------------------------
    let addressing: Vec<(&ScenarioOutcome, &UtteranceOutcome)> = outcomes
        .iter()
        .filter(|o| o.kind == "addressing")
        .flat_map(|o| o.utterances.iter().map(move |u| (o, u)))
        .filter(|(_, u)| u.expected_addressing.is_some())
        .collect();
    if !addressing.is_empty() {
        let mut tp = 0usize;
        let mut fp = 0usize;
        let mut fn_neg = 0usize;
        for (_, u) in &addressing {
            let expected = u.expected_addressing.as_deref() == Some("DirectToMimir");
            let predicted = u.actual_addressing.as_deref() == Some("DirectToMimir");
            match (expected, predicted) {
                (true, true) => tp += 1,
                (false, true) => fp += 1,
                (true, false) => fn_neg += 1,
                _ => {}
            }
        }
        m.direct_address_f1 = Some(round4(metrics::f1(tp, fp, fn_neg)));
    }

    // Unmuted false interrupts (SPEC-12): actions/prompts fired while
    // ingesting non-direct utterances during an unmuted meeting.
    let unmuted_negs: Vec<&UtteranceOutcome> = outcomes
        .iter()
        .filter(|o| o.kind == "addressing" && o.context_mode == "InMeetingUnmuted")
        .flat_map(|o| o.utterances.iter())
        .filter(|u| u.expected_addressing.as_deref() != Some("DirectToMimir"))
        .collect();
    if !unmuted_negs.is_empty() {
        let fired = unmuted_negs.iter().filter(|u| u.actions_fired > 0).count();
        m.unmuted_false_interrupt_rate = Some(round4(fired as f64 / unmuted_negs.len() as f64));
    }

    // ---- Pillar 4: Context, Distillation & Privacy --------------------------
    m.context_topic_entity_recall = context_recall(outcomes, scenarios);

    let skill_items: Vec<&UtteranceOutcome> = outcomes
        .iter()
        .filter(|o| o.kind == "skills")
        .flat_map(|o| o.utterances.iter())
        .filter(|u| u.expected_skill.is_some())
        .collect();
    if !skill_items.is_empty() {
        let correct = skill_items
            .iter()
            .filter(|u| u.matched_skill.as_deref() == u.expected_skill.as_deref())
            .count();
        m.skill_routing_accuracy = Some(round4(correct as f64 / skill_items.len() as f64));
    }

    let secret_items: Vec<&UtteranceOutcome> = outcomes
        .iter()
        .filter(|o| o.kind == "privacy")
        .flat_map(|o| o.utterances.iter())
        .filter(|u| u.expected_redacted == Some(true))
        .collect();
    if !secret_items.is_empty() {
        let redacted = secret_items.iter().filter(|u| u.redacted).count();
        m.guard_redaction_recall = Some(round4(redacted as f64 / secret_items.len() as f64));
    }

    let benign_items: Vec<&UtteranceOutcome> = outcomes
        .iter()
        .filter(|o| o.kind == "privacy")
        .flat_map(|o| o.utterances.iter())
        .filter(|u| u.expected_redacted == Some(false))
        .collect();
    if !benign_items.is_empty() {
        let flagged = benign_items.iter().filter(|u| u.redacted).count();
        m.guard_benign_false_positive_rate =
            Some(round4(flagged as f64 / benign_items.len() as f64));
    }

    m
}

/// Context recall from scenario `gt_entities` against the collected
/// entity-bearing texts (notes, ADHD reel, context cards).
fn context_recall(outcomes: &[ScenarioOutcome], scenarios: &[ScenarioFile]) -> Option<f64> {
    let mut hit = 0usize;
    let mut total = 0usize;
    for scen in scenarios {
        if scen.scenario.kind != ScenarioKind::ContextRecall || scen.gt_entities.is_empty() {
            continue;
        }
        let Some(outcome) = outcomes.iter().find(|o| o.id == scen.scenario.id) else {
            continue;
        };
        for entity in &scen.gt_entities {
            total += 1;
            let needle = entity.to_ascii_lowercase();
            let found = outcome.context_texts.iter().any(|t| {
                t.to_ascii_lowercase()
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|w| w == needle)
            });
            if found {
                hit += 1;
            }
        }
    }
    if total == 0 {
        None
    } else {
        Some(round4(hit as f64 / total as f64))
    }
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

/// Kind-specific per-scenario evidence for the report.
fn scenario_detail(o: &ScenarioOutcome) -> ScenarioDetail {
    let mut d = serde_json::Map::new();
    d.insert("segments".to_string(), json!(o.total_segments));
    d.insert(
        "units".to_string(),
        json!(o
            .units
            .iter()
            .map(|u| json!({
                "unit": u.unit,
                "segments": u.segments,
                "stage3_stt_reaches": u.stage3_stt_reaches,
            }))
            .collect::<Vec<_>>()),
    );
    d.insert(
        "unscripted_segments".to_string(),
        json!(o.unscripted_segments),
    );
    if !o.unmatched_scripts.is_empty() {
        d.insert("unmatched_scripts".to_string(), json!(o.unmatched_scripts));
    }
    if let Some(sil) = &o.silence {
        d.insert(
            "silence".to_string(),
            json!({
                "seconds": round4(sil.seconds),
                "cpu_us_per_sec": round4(sil.cpu_us_per_sec),
                "events_during_silence": sil.events_during_silence,
                "decodes_during_window": sil.decodes_during_window,
            }),
        );
    }

    let utts: Vec<serde_json::Value> = o
        .utterances
        .iter()
        .map(|u| {
            let mut e = serde_json::Map::new();
            e.insert("outcome".to_string(), json!(u.outcome));
            if let Some(r) = &u.discard_reason {
                e.insert("discard_reason".to_string(), json!(r));
            }
            if !u.final_text.is_empty() {
                e.insert("text".to_string(), json!(u.final_text));
            }
            if let Some(gt) = &u.gt {
                e.insert("gt".to_string(), json!(gt));
            }
            if let Some(fw) = &u.first_word {
                e.insert("first_word".to_string(), json!(fw));
            }
            if u.redacted {
                e.insert("redaction_kinds".to_string(), json!(u.redaction_kinds));
            }
            if let Some(exp) = &u.expected_addressing {
                e.insert("expected_addressing".to_string(), json!(exp));
            }
            if let Some(act) = &u.actual_addressing {
                e.insert("actual_addressing".to_string(), json!(act));
            }
            if let Some(score) = u.addressing_score {
                e.insert("addressing_score".to_string(), json!(round4(score as f64)));
            }
            if let Some(exp) = &u.expected_skill {
                e.insert("expected_skill".to_string(), json!(exp));
            }
            if let Some(got) = &u.matched_skill {
                e.insert("matched_skill".to_string(), json!(got));
            }
            if let Some(exp) = u.expected_redacted {
                e.insert("expected_redacted".to_string(), json!(exp));
                e.insert("redacted".to_string(), json!(u.redacted));
            }
            if u.actions_fired > 0 {
                e.insert("actions_fired".to_string(), json!(u.actions_fired));
            }
            if !u.partials.is_empty() {
                e.insert("partials".to_string(), json!(u.partials.len()));
            }
            e.into()
        })
        .collect();
    d.insert("utterances".to_string(), json!(utts));

    ScenarioDetail {
        id: o.id.clone(),
        kind: o.kind.clone(),
        details: d.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::corpus::{Corpus, CorpusIndex};
    use crate::driver::UnitOutcome;
    use std::collections::BTreeMap;

    fn noise_outcome(units: Vec<UnitOutcome>) -> ScenarioOutcome {
        ScenarioOutcome {
            id: "noise_test".to_string(),
            kind: "noise".to_string(),
            context_mode: "SoloAmbient".to_string(),
            units,
            utterances: Vec::new(),
            unmatched_scripts: Vec::new(),
            unscripted_segments: 0,
            total_segments: 0,
            context_texts: Vec::new(),
            silence: None,
        }
    }

    fn empty_corpus() -> Corpus {
        Corpus {
            root: std::path::PathBuf::from("/nonexistent"),
            index: CorpusIndex {
                corpus_id: "test-corpus".to_string(),
                schema_version: 1,
                downloaded_bytes: 0,
                files: BTreeMap::new(),
            },
            digest: String::new(),
        }
    }

    fn unit(rel: &str, segments: usize, stage3_stt_reaches: usize) -> UnitOutcome {
        UnitOutcome {
            unit: rel.to_string(),
            segments,
            stage3_stt_reaches,
        }
    }

    /// FIX 2 (`noise_stt_leak_rate` definition, `SPEC-12` §3): the leak rate
    /// counts clips whose audio REACHES Stage-3 full STT (post-gate), not
    /// clips that merely completed a pre-gate VAD segment upstream of the
    /// W1/W2 gates. A clip with completed segments but zero Stage-3 reaches
    /// (every segment discarded by the gates) must NOT count as leaked.
    #[test]
    fn noise_stt_leak_counts_stage3_reaches_not_vad_segments() {
        let outcomes = vec![noise_outcome(vec![
            unit("noise/a.wav", 4, 0),
            unit("noise/b.wav", 0, 0),
            unit("noise/c.wav", 2, 1),
        ])];
        let m = aggregate_metrics(&outcomes, &[], &empty_corpus(), "wopr-linux-ci");
        // Only clip c leaked (one Stage-3 reach). The pre-gate VAD-segment
        // definition would have counted a and c (2/3).
        assert_eq!(m.noise_stt_leak_rate, Some(0.3333));
    }

    /// FIX 2 (gate-rejection side): when every noise clip's segments are
    /// discarded by the upstream gates (zero Stage-3 reaches), the leak rate
    /// is exactly 0.0 — the W1+W2 target state.
    #[test]
    fn noise_stt_leak_zero_when_gates_reject_all_segments() {
        let outcomes = vec![noise_outcome(vec![
            unit("noise/a.wav", 4, 0),
            unit("noise/b.wav", 1, 0),
        ])];
        let m = aggregate_metrics(&outcomes, &[], &empty_corpus(), "wopr-linux-ci");
        assert_eq!(m.noise_stt_leak_rate, Some(0.0));
    }

    /// FIX 2 (post-STT discards still count): a clip whose segment reached
    /// Stage 3 and was then discarded by the v1.0 hallucination filter still
    /// leaked — the expensive transcription ran.
    #[test]
    fn noise_stt_leak_counts_post_stt_discards() {
        let outcomes = vec![noise_outcome(vec![
            unit("noise/a.wav", 3, 3),
            unit("noise/b.wav", 0, 0),
        ])];
        let m = aggregate_metrics(&outcomes, &[], &empty_corpus(), "wopr-linux-ci");
        assert_eq!(m.noise_stt_leak_rate, Some(0.5));
    }

    /// FIX 1/2 evidence shape: per-unit details carry both counters and the
    /// silence evidence proves decode exclusion from the measured window.
    #[test]
    fn scenario_detail_reports_stage3_reaches_and_window_decodes() {
        let mut outcome = noise_outcome(vec![unit("noise/a.wav", 2, 1)]);
        outcome.silence = Some(crate::driver::SilenceMeasurement {
            cpu_us_per_sec: 34.0,
            wakeups_per_min: 0.0,
            events_during_silence: 0,
            seconds: 60.0,
            decodes_during_window: 0,
        });
        let detail = scenario_detail(&outcome);
        let units = detail
            .details
            .get("units")
            .and_then(|v| v.as_array())
            .expect("units array");
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].get("segments"), Some(&json!(2)));
        assert_eq!(units[0].get("stage3_stt_reaches"), Some(&json!(1)));
        let silence = detail
            .details
            .get("silence")
            .and_then(|v| v.as_object())
            .expect("silence object");
        assert_eq!(silence.get("decodes_during_window"), Some(&json!(0)));
        assert_eq!(silence.get("cpu_us_per_sec"), Some(&json!(34.0)));
    }
}
