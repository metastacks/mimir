//! Scenario model: `eval/scenarios/*.toml` declarative replay scripts.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::Path;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioFile {
    pub scenario: ScenarioMeta,
    #[serde(default)]
    pub stream: Vec<StreamUnit>,
    #[serde(default)]
    pub utterance: Vec<UtteranceScript>,
    /// Replay profile for noise clips: hypotheses applied to leaked segments
    /// in order (cycled when a clip leaks more segments than scripts).
    #[serde(default)]
    pub segment_hyps: Vec<String>,
    /// Ground-truth entities for `context_recall` scenarios.
    #[serde(default)]
    pub gt_entities: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioMeta {
    pub id: String,
    pub kind: ScenarioKind,
    pub description: String,
    #[serde(default)]
    pub context_mode: String,
    /// Default digital-silence gap pushed after each stream unit.
    #[serde(default = "default_gap_ms")]
    pub carrier_gap_ms: u64,
    /// Force an ambient brain flush after every finalized utterance
    /// (`context_recall` scenarios).
    #[serde(default)]
    pub flush_per_utterance: bool,
}

fn default_gap_ms() -> u64 {
    1_000
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScenarioKind {
    CleanSpeech,
    NoisySpeech,
    Noise,
    Bleed,
    Silence,
    Cadence,
    MultiSpeaker,
    Addressing,
    Skills,
    Privacy,
    ContextRecall,
}

impl ScenarioKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ScenarioKind::CleanSpeech => "clean_speech",
            ScenarioKind::NoisySpeech => "noisy_speech",
            ScenarioKind::Noise => "noise",
            ScenarioKind::Bleed => "bleed",
            ScenarioKind::Silence => "silence",
            ScenarioKind::Cadence => "cadence",
            ScenarioKind::MultiSpeaker => "multi_speaker",
            ScenarioKind::Addressing => "addressing",
            ScenarioKind::Skills => "skills",
            ScenarioKind::Privacy => "privacy",
            ScenarioKind::ContextRecall => "context_recall",
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamUnit {
    /// Corpus-relative path (e.g. `clean/jfk.wav`).
    pub unit: String,
    /// Digital-silence gap after this unit (defaults to `carrier_gap_ms`).
    pub gap_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UtteranceScript {
    /// Ground-truth spoken text (WER pool for `clean_speech`/`noisy_speech`).
    #[serde(default)]
    pub gt: Option<String>,
    /// Final STT hypothesis the deterministic replay profile emits.
    #[serde(default)]
    pub final_hyp: Option<String>,
    /// Hypothesis variant used when the captured segment started after the
    /// scripted speech onset (VAD clipped the first word).
    #[serde(default)]
    pub hyp_onset_clipped: Option<String>,
    /// Stream-timeline position (ms) where this utterance's speech begins.
    #[serde(default)]
    pub onset_at_ms: Option<u64>,
    /// Expected first spoken word (onset recall pool, `clean_speech` only).
    #[serde(default)]
    pub first_word: Option<String>,
    /// Evolving streaming preview sequence (each entry <= 4 words: the engine
    /// previews the first 4 tokens of the active script).
    #[serde(default)]
    pub partials: Vec<String>,
    /// `final` (a TranscriptEvent::Final is expected) or `discarded`.
    #[serde(default)]
    pub expect: Option<String>,
    /// Expected `AddressingClass` label (`addressing` scenarios).
    #[serde(default)]
    pub expect_addressing: Option<String>,
    /// Expected routed skill id (`skills` scenarios).
    #[serde(default)]
    pub expect_skill: Option<String>,
    /// Expected guard redaction verdict (`privacy` scenarios).
    #[serde(default)]
    pub expect_redacted: Option<bool>,
}

/// Load and validate every `*.toml` scenario in `dir` (sorted by file name).
pub fn load_scenarios(dir: &Path) -> Result<Vec<(String, ScenarioFile)>> {
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("reading scenarios dir {}", dir.display()))?
        .filter_map(|e| e.ok().map(|p| p.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
        .collect();
    files.sort();
    if files.is_empty() {
        bail!("no scenario TOMLs found in {}", dir.display());
    }
    let mut out = Vec::new();
    for path in files {
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let scen: ScenarioFile =
            toml::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
        if scen.stream.is_empty() {
            bail!(
                "{}: at least one [[stream]] unit is required",
                path.display()
            );
        }
        out.push((
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            scen,
        ));
    }
    Ok(out)
}
