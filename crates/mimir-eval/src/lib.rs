//! `mimir-eval` (`SPEC-12`): deterministic four-pillar evaluation harness that
//! drives the exact production crate pipeline (`StreamingResampler` ->
//! `EnergySpectralVad` -> `SpeechSegmentPipeline` -> `SttCoordinator` ->
//! `SpeechGuard` -> `ContextEngine` -> `SlidingWindowBrain` -> `SkillRunner`)
//! over a compact, 100% SHA-256-pinned public corpus (`REQ-EVL-01`/`REQ-EVL-02`),
//! verifies back-to-back repeatability (`REQ-EVL-03`), and enforces regression
//! gates against the locked `v1.0` baseline (`REQ-EVL-04`).
//!
//! Measurement hygiene (harness fixes, profiled 2026-12):
//! - `silence_cpu_us_per_sec` covers only the product pipeline: corpus WAV
//!   audio is decoded BEFORE the measured window opens, so the harness's own
//!   `hound` decode (measurement scaffolding) can never inflate the metric.
//! - `noise_stt_leak_rate` counts Stage-3 full-STT reaches (post-gate
//!   `SttEngine::finalize` invocations) per `SPEC-12` §3, not pre-gate VAD
//!   segment completions in `mimir-audio` (which sit upstream of the W1
//!   earshot cascade and W2 spoken-language gate and cannot measure real
//!   leakage).

pub mod brain_eval;
pub mod cli;
pub mod corpus;
pub mod driver;
pub mod metrics;
pub mod report;
pub mod runner;
pub mod scenario;

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Schema of the versioned baseline / eval-report JSON (`REQ-EVL-02`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvalReport {
    pub schema_version: u32,
    pub generator: String,
    /// Execution profile (`wopr-linux-ci` default; `apple-silicon` on macOS).
    pub profile: String,
    pub corpus: CorpusSummary,
    pub metrics: Metrics,
    /// Per-scenario details, sorted by scenario id for byte-stable output.
    pub scenarios: Vec<ScenarioDetail>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CorpusSummary {
    pub corpus_id: String,
    /// SHA-256 over the canonical (path, digest) set of every corpus file.
    pub digest: String,
    pub files: usize,
    pub downloaded_bytes: u64,
}

/// The four-pillar scorecard (`SPEC-12` §3). Timing/memory fields are `None`
/// when the executing profile cannot measure them.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Metrics {
    // Pillar 1 — Efficiency & Power
    pub silence_cpu_us_per_sec: Option<f64>,
    pub noise_stt_leak_rate: Option<f64>,
    pub idle_timer_wakeups_per_min: Option<f64>,
    pub daemon_idle_rss_mb: Option<f64>,
    // Pillar 2 — Content Accuracy & Stability
    pub clean_speech_wer: Option<f64>,
    pub noisy_10db_wer: Option<f64>,
    pub onset_first_word_recall: Option<f64>,
    pub noise_hallucination_fph: Option<f64>,
    pub streaming_normalized_erasure: Option<f64>,
    // Pillar 3 — Speaker & Addressing Fidelity
    pub direct_address_f1: Option<f64>,
    pub unmuted_false_interrupt_rate: Option<f64>,
    pub bleed_rejection_rate: Option<f64>,
    // Pillar 4 — Context, Distillation & Privacy
    pub context_topic_entity_recall: Option<f64>,
    pub skill_routing_accuracy: Option<f64>,
    pub guard_redaction_recall: Option<f64>,
    pub guard_benign_false_positive_rate: Option<f64>,
}

impl Metrics {
    /// Deterministic accuracy/recall/leak/erasure metrics that MUST match across
    /// back-to-back runs within 0.1% (`REQ-EVL-03`). CPU timing and RSS are
    /// exempt (machine-dependent), as is the always-null Linux RSS.
    pub fn deterministic_pairs(&self) -> Vec<(&'static str, f64)> {
        let mut out = Vec::new();
        let mut push = |name: &'static str, v: Option<f64>| {
            if let Some(v) = v {
                out.push((name, v));
            }
        };
        push("noise_stt_leak_rate", self.noise_stt_leak_rate);
        push(
            "idle_timer_wakeups_per_min",
            self.idle_timer_wakeups_per_min,
        );
        push("clean_speech_wer", self.clean_speech_wer);
        push("noisy_10db_wer", self.noisy_10db_wer);
        push("onset_first_word_recall", self.onset_first_word_recall);
        push("noise_hallucination_fph", self.noise_hallucination_fph);
        push(
            "streaming_normalized_erasure",
            self.streaming_normalized_erasure,
        );
        push("direct_address_f1", self.direct_address_f1);
        push(
            "unmuted_false_interrupt_rate",
            self.unmuted_false_interrupt_rate,
        );
        push("bleed_rejection_rate", self.bleed_rejection_rate);
        push(
            "context_topic_entity_recall",
            self.context_topic_entity_recall,
        );
        push("skill_routing_accuracy", self.skill_routing_accuracy);
        push("guard_redaction_recall", self.guard_redaction_recall);
        push(
            "guard_benign_false_positive_rate",
            self.guard_benign_false_positive_rate,
        );
        out
    }
}

/// Per-scenario evidence recorded into the report.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScenarioDetail {
    pub id: String,
    pub kind: String,
    /// Kind-specific deterministic evidence (segment counts, per-utterance
    /// outcomes, matched skills, redaction verdicts, ...).
    pub details: serde_json::Value,
}

/// Locate the repository root (contains `specs/manifest.yaml`), mirroring the
/// harness discovery so `cargo run -p mimir-eval` works from any cwd.
pub fn find_repo_root() -> anyhow::Result<PathBuf> {
    if let Ok(cwd) = std::env::current_dir() {
        let mut dir: Option<&Path> = Some(&cwd);
        while let Some(d) = dir {
            if d.join("specs/manifest.yaml").is_file() {
                return Ok(d.to_path_buf());
            }
            dir = d.parent();
        }
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .ok_or_else(|| anyhow::anyhow!("locating workspace root"))?
        .to_path_buf();
    Ok(root)
}
