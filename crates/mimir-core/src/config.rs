use crate::events::RecordingMode;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Non-secret user configuration (`SPEC-01`, `SPEC-05`, `AC-019`).
///
/// Invariant: ZERO API keys, OAuth tokens, or passwords are stored in `MimirConfig`.
/// Secrets live exclusively in OS Keychain / encrypted `gws` keyring stores.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MimirConfig {
    pub audio: AudioConfig,
    pub stt: SttConfig,
    pub guard: GuardConfig,
    pub brain: BrainConfig,
    pub connectors: ConnectorsConfig,
    pub actions: ActionsConfig,
    pub ui: UiConfig,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub pinned_device_uid: Option<String>,
    pub fallback_device_uids: Vec<String>,
    pub recording_mode: RecordingMode,
    pub pre_roll_ms: u32,
    pub hangover_silence_ms: u32,
    pub max_utterance_ms: u32,
    pub speech_start_threshold: f32,
    pub speech_end_threshold: f32,
    pub vad_floor_rms: f32,
    pub vad_snr_min: f32,
    pub speech_start_frames: u32,
    pub audio_retention_days: u32,
    pub transcript_retention_days: u32,
    pub opus_bitrate_bps: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SttConfig {
    pub engine: String, // "parakeet-coreml" | "whisper-metal" | "local-preview"
    pub model_dir: Option<PathBuf>,
    pub unload_after_idle_mins: Option<u32>,
    pub custom_vocabulary: Vec<String>,
    pub agc_max_gain: f32,
    pub partial_stride_ms: u32,
}

/// Live-adjustable acoustic VAD, endpointing, AGC, and streaming-partial tuning
/// parameters (`SPEC-01`, `SPEC-07`).
///
/// Defaults match the verified `mimir-eval` baseline bit-for-bit; runtime UI
/// changes apply immediately in `mimird` without restart and can optionally be
/// persisted to `config.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeAudioTuning {
    /// Hard Stage-0 noise-gate floor in linear RMS (default `0.012` ≈ `-38.4 dBFS`).
    pub vad_floor_rms: f32,
    /// Minimum SNR ratio above adaptive room noise floor (default `3.0`).
    pub vad_snr_min: f32,
    /// VAD probability threshold to start speech (onset hysteresis, default `0.55`).
    pub speech_start_threshold: f32,
    /// VAD probability threshold to keep speech active (continuation hysteresis, default `0.35`).
    pub speech_end_threshold: f32,
    /// Consecutive voiced 32 ms frames required to trigger speech onset (default `5` = `160 ms`).
    pub speech_start_frames: u32,
    /// Endpointing hangover timeout in ms before finalizing after silence (default `600 ms`).
    pub hangover_silence_ms: u32,
    /// Max automatic gain boost applied to quiet desk speech before Whisper (default `4.0×`).
    pub agc_max_gain: f32,
    /// Live streaming partial update interval in ms (`0` = disabled, default `1200 ms`).
    pub partial_stride_ms: u32,
}

impl Default for RuntimeAudioTuning {
    fn default() -> Self {
        Self {
            vad_floor_rms: 0.012,
            vad_snr_min: 3.0,
            speech_start_threshold: 0.55,
            speech_end_threshold: 0.35,
            speech_start_frames: 5,
            hangover_silence_ms: 600,
            agc_max_gain: 4.0,
            partial_stride_ms: 1_200,
        }
    }
}

impl RuntimeAudioTuning {
    /// Preset for quiet desk-distance speech right above the room noise floor.
    pub fn preset_soft_desk() -> Self {
        Self {
            vad_floor_rms: 0.006,
            vad_snr_min: 2.0,
            speech_start_threshold: 0.35,
            speech_end_threshold: 0.15,
            speech_start_frames: 3,
            hangover_silence_ms: 1_100,
            agc_max_gain: 5.5,
            partial_stride_ms: 1_000,
        }
    }

    /// Preset for deliberate, conversational speech with longer mid-sentence pauses.
    pub fn preset_long_thoughts() -> Self {
        Self {
            vad_floor_rms: 0.008,
            vad_snr_min: 2.2,
            speech_start_threshold: 0.40,
            speech_end_threshold: 0.18,
            speech_start_frames: 4,
            hangover_silence_ms: 1_500,
            agc_max_gain: 4.5,
            partial_stride_ms: 1_000,
        }
    }

    /// Preset for noisy rooms or loud external speaker bleed.
    pub fn preset_noisy_room() -> Self {
        Self {
            vad_floor_rms: 0.016,
            vad_snr_min: 3.5,
            speech_start_threshold: 0.60,
            speech_end_threshold: 0.40,
            speech_start_frames: 6,
            hangover_silence_ms: 550,
            agc_max_gain: 3.0,
            partial_stride_ms: 1_400,
        }
    }

    /// Returns a clamped copy obeying safe acoustic and hysteresis invariants
    /// (`speech_end_threshold <= speech_start_threshold`).
    pub fn sanitized(&self) -> Self {
        let vad_floor_rms = self.vad_floor_rms.clamp(0.002, 0.040);
        let vad_snr_min = self.vad_snr_min.clamp(1.2, 6.0);
        let speech_start_threshold = self.speech_start_threshold.clamp(0.15, 0.90);
        let speech_end_threshold = self
            .speech_end_threshold
            .clamp(0.05, speech_start_threshold);
        let speech_start_frames = self.speech_start_frames.clamp(2, 15);
        let hangover_silence_ms = self.hangover_silence_ms.clamp(250, 3_000);
        let agc_max_gain = self.agc_max_gain.clamp(1.0, 8.0);
        let partial_stride_ms = if self.partial_stride_ms == 0 {
            0
        } else {
            self.partial_stride_ms.clamp(400, 4_000)
        };
        Self {
            vad_floor_rms,
            vad_snr_min,
            speech_start_threshold,
            speech_end_threshold,
            speech_start_frames,
            hangover_silence_ms,
            agc_max_gain,
            partial_stride_ms,
        }
    }

    /// Converts `vad_floor_rms` into dBFS (e.g. `0.012 -> -38.4`).
    pub fn vad_floor_dbfs(&self) -> f32 {
        20.0 * self.vad_floor_rms.max(1e-6).log10()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct GuardConfig {
    pub scrub_audio_on_secret: bool,
    pub sensitive_cooldown_ms: u32,
    pub custom_secret_cues: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct BrainConfig {
    pub fast_provider: String, // "gemini-flash" | "ollama" | "heuristic-local"
    pub deep_provider: String, // "gemini-pro" | "claude" | "heuristic-local"
    pub gemini_fast_model: String,
    pub gemini_deep_model: String,
    pub ollama_endpoint: String,
    pub ollama_model: String,
    pub ollama_embedding_model: String,
    pub batch_quiet_window_ms: u64,
    pub batch_word_threshold: usize,
    pub batch_max_staleness_ms: u64,
    pub max_hot_window_utterances: usize,
    pub hot_window_max_age_secs: u64,
    pub max_context_tokens: usize,
    pub recent_episode_summaries_max: usize,
    pub block_coalesce_window_ms: i64,
    pub adhd_reel_min_update_interval_ms: i64,
    pub prefetch_cooldown_secs: u64,
    pub long_term_theme_min_dwell_secs: u64,
    pub long_term_theme_confirmations: u32,
    /// Cosine-similarity floor (`0.20..=0.85`, default `0.52`) below which an
    /// embedded utterance signals semantic drift away from the anchored long-term theme.
    pub embedding_drift_threshold_pct: u32,
}

/// Live-adjustable sliding context window, episode carry-over, batching, block
/// coalescing, ADHD reel cadence, and prefetch cooldown parameters (`SPEC-04`, `SPEC-07`).
///
/// Defaults match the verified `mimir-eval` baseline bit-for-bit; runtime UI
/// changes apply immediately in `mimird` without restarting and can optionally
/// be persisted to `config.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeBrainTuning {
    /// Maximum recent utterances kept in the hot sliding window (`1..=60`, default `25`).
    pub hot_window_max_utterances: usize,
    /// Maximum age (seconds) of utterances kept in the hot window (`15..=600`, default `120`).
    pub hot_window_max_age_secs: u64,
    /// Prompt token ceiling for ambient & direct interpretations (`500..=8000`, default `2500`).
    pub max_context_tokens: usize,
    /// Compacted older episode summaries re-injected into prompts (`0..=8`, default `5`).
    pub recent_episode_summaries_max: usize,
    /// Quiet pause (ms) before triggering an ambient interpretation pass (`1000..=12000`, default `4000`).
    pub batch_quiet_window_ms: u64,
    /// Accumulated words forcing an interpretation refresh mid-speech (`10..=150`, default `50`).
    pub batch_word_threshold: usize,
    /// Maximum wait (ms) before forcing a refresh during continuous talk (`4000..=45000`, default `15000`).
    pub batch_max_staleness_ms: u64,
    /// Quiet gap (ms) before starting a new timeline interpretation block (`1500..=15000`, default `4000`).
    pub block_coalesce_window_ms: i64,
    /// Minimum interval (ms) between ADHD Context Reel topic switches (`1500..=30000`, default `8000`).
    pub adhd_reel_min_update_interval_ms: i64,
    /// Deduplication cooldown (seconds) before re-querying connectors for the same entity (`15..=600`, default `300`).
    pub prefetch_cooldown_secs: u64,
    /// Minimum dwell time (seconds) before an anchored long-term theme can shift (`0..=600`, default `60`).
    pub long_term_theme_min_dwell_secs: u64,
    /// Consecutive divergent batches required to promote a new long-term theme (`1..=6`, default `2`).
    pub long_term_theme_confirmations: u32,
    /// Cosine-similarity threshold in percent (`20..=85`, default `52` = `0.52`)
    /// below which System-1 embeddings flag semantic drift from the long-term theme.
    pub embedding_drift_threshold_pct: u32,
}

impl Default for RuntimeBrainTuning {
    fn default() -> Self {
        Self {
            hot_window_max_utterances: 25,
            hot_window_max_age_secs: 120,
            max_context_tokens: 2_500,
            recent_episode_summaries_max: 5,
            batch_quiet_window_ms: 4_000,
            batch_word_threshold: 50,
            batch_max_staleness_ms: 15_000,
            block_coalesce_window_ms: 4_000,
            adhd_reel_min_update_interval_ms: 8_000,
            prefetch_cooldown_secs: 300,
            long_term_theme_min_dwell_secs: 60,
            long_term_theme_confirmations: 2,
            embedding_drift_threshold_pct: 52,
        }
    }
}

impl RuntimeBrainTuning {
    /// Short, tight memory: only the most recent few utterances shape interpretation
    /// with zero older-episode carry-over.
    pub fn preset_laser_focus() -> Self {
        Self {
            hot_window_max_utterances: 4,
            hot_window_max_age_secs: 35,
            max_context_tokens: 1_000,
            recent_episode_summaries_max: 0,
            batch_quiet_window_ms: 2_500,
            batch_word_threshold: 25,
            batch_max_staleness_ms: 8_000,
            block_coalesce_window_ms: 2_500,
            adhd_reel_min_update_interval_ms: 3_000,
            prefetch_cooldown_secs: 60,
            long_term_theme_min_dwell_secs: 20,
            long_term_theme_confirmations: 1,
            embedding_drift_threshold_pct: 58,
        }
    }

    /// Snappy, live responsiveness with medium short-term context.
    pub fn preset_rapid_live() -> Self {
        Self {
            hot_window_max_utterances: 10,
            hot_window_max_age_secs: 75,
            max_context_tokens: 1_800,
            recent_episode_summaries_max: 2,
            batch_quiet_window_ms: 1_800,
            batch_word_threshold: 20,
            batch_max_staleness_ms: 7_000,
            block_coalesce_window_ms: 3_000,
            adhd_reel_min_update_interval_ms: 2_500,
            prefetch_cooldown_secs: 45,
            long_term_theme_min_dwell_secs: 30,
            long_term_theme_confirmations: 1,
            embedding_drift_threshold_pct: 55,
        }
    }

    /// Deep conversational continuity for long technical meetings or brainstorming.
    pub fn preset_deep_meeting() -> Self {
        Self {
            hot_window_max_utterances: 45,
            hot_window_max_age_secs: 360,
            max_context_tokens: 5_000,
            recent_episode_summaries_max: 8,
            batch_quiet_window_ms: 5_000,
            batch_word_threshold: 70,
            batch_max_staleness_ms: 20_000,
            block_coalesce_window_ms: 6_000,
            adhd_reel_min_update_interval_ms: 12_000,
            prefetch_cooldown_secs: 300,
            long_term_theme_min_dwell_secs: 120,
            long_term_theme_confirmations: 3,
            embedding_drift_threshold_pct: 46,
        }
    }

    /// Returns a bounds-clamped copy obeying safe memory & batching invariants.
    pub fn sanitized(&self) -> Self {
        Self {
            hot_window_max_utterances: self.hot_window_max_utterances.clamp(1, 60),
            hot_window_max_age_secs: self.hot_window_max_age_secs.clamp(5, 600),
            max_context_tokens: self.max_context_tokens.clamp(400, 8_000),
            recent_episode_summaries_max: self.recent_episode_summaries_max.clamp(0, 8),
            batch_quiet_window_ms: self.batch_quiet_window_ms.clamp(100, 12_000),
            batch_word_threshold: self.batch_word_threshold.clamp(1, 150),
            batch_max_staleness_ms: self.batch_max_staleness_ms.clamp(500, 45_000),
            block_coalesce_window_ms: self.block_coalesce_window_ms.clamp(500, 15_000),
            adhd_reel_min_update_interval_ms: self
                .adhd_reel_min_update_interval_ms
                .clamp(0, 30_000),
            prefetch_cooldown_secs: self.prefetch_cooldown_secs.clamp(5, 600),
            long_term_theme_min_dwell_secs: self.long_term_theme_min_dwell_secs.clamp(0, 600),
            long_term_theme_confirmations: self.long_term_theme_confirmations.clamp(1, 6),
            embedding_drift_threshold_pct: self.embedding_drift_threshold_pct.clamp(20, 85),
        }
    }

    /// Returns the embedding cosine-similarity drift threshold as `f32` (`0.20..=0.85`).
    pub fn embedding_drift_threshold(&self) -> f32 {
        (self.embedding_drift_threshold_pct.clamp(20, 85) as f32) / 100.0
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectorsConfig {
    pub gws_default_config_dir: PathBuf,
    pub gws_profiles: BTreeMap<String, PathBuf>,
    pub obsidian_vaults: Vec<PathBuf>,
    pub granola_mcp_endpoint: String,
    pub enable_slmrs: bool,
    pub plugins_dir: Option<PathBuf>,
    pub skills_dirs: Vec<PathBuf>,
    pub ambient_cooldown_secs: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ActionsConfig {
    pub auto_open_confidence_threshold: u8,
    pub allowed_open_roots: Vec<PathBuf>,
    pub prefer_obsidian_uri: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub width: u32,
    pub height: u32,
    pub start_pinned: bool,
    pub screen_share_safe: bool,
    pub meet_extension_ws_port: u16,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            pinned_device_uid: None,
            fallback_device_uids: Vec::new(),
            recording_mode: RecordingMode::VadGatedOpus,
            pre_roll_ms: 3_000,
            hangover_silence_ms: 600,
            max_utterance_ms: 30_000,
            speech_start_threshold: 0.55,
            speech_end_threshold: 0.35,
            vad_floor_rms: 0.012,
            vad_snr_min: 3.0,
            speech_start_frames: 5,
            audio_retention_days: 14,
            transcript_retention_days: 90,
            opus_bitrate_bps: 20_000,
        }
    }
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            engine: "parakeet-coreml".to_string(),
            model_dir: None,
            unload_after_idle_mins: Some(2),
            custom_vocabulary: vec![
                "Mimir".to_string(),
                "Granola".to_string(),
                "Obsidian".to_string(),
                "Dioxus".to_string(),
            ],
            agc_max_gain: 4.0,
            partial_stride_ms: 1_200,
        }
    }
}

impl Default for GuardConfig {
    fn default() -> Self {
        Self {
            scrub_audio_on_secret: true,
            sensitive_cooldown_ms: 8_000,
            custom_secret_cues: Vec::new(),
        }
    }
}

impl Default for BrainConfig {
    fn default() -> Self {
        Self {
            fast_provider: "gemini-flash".to_string(),
            deep_provider: "gemini-pro".to_string(),
            gemini_fast_model: "gemini-2.5-flash".to_string(),
            gemini_deep_model: "gemini-2.5-pro".to_string(),
            ollama_endpoint: "http://127.0.0.1:11434".to_string(),
            ollama_model: "llama3.2:3b".to_string(),
            ollama_embedding_model: "qwen3-embedding:0.6b".to_string(),
            batch_quiet_window_ms: 4_000,
            batch_word_threshold: 50,
            batch_max_staleness_ms: 15_000,
            max_hot_window_utterances: 25,
            hot_window_max_age_secs: 120,
            max_context_tokens: 2_500,
            recent_episode_summaries_max: 5,
            block_coalesce_window_ms: 4_000,
            adhd_reel_min_update_interval_ms: 8_000,
            prefetch_cooldown_secs: 300,
            long_term_theme_min_dwell_secs: 60,
            long_term_theme_confirmations: 2,
            embedding_drift_threshold_pct: 52,
        }
    }
}

impl Default for ConnectorsConfig {
    fn default() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let default_gws = home.join(".config").join("gws");
        let mut profiles = BTreeMap::new();
        profiles.insert("work".to_string(), default_gws.clone());
        profiles.insert(
            "personal".to_string(),
            home.join(".config").join("gws-personal"),
        );

        let default_vault = home.join("Documents").join("Obsidian").join("Chris HQ");
        let obsidian_vaults = if default_vault.exists() {
            vec![default_vault]
        } else {
            Vec::new()
        };

        Self {
            gws_default_config_dir: default_gws,
            gws_profiles: profiles,
            obsidian_vaults,
            granola_mcp_endpoint: "https://mcp.granola.ai/mcp".to_string(),
            enable_slmrs: true,
            plugins_dir: None,
            skills_dirs: vec![home.join(".agents").join("skills")],
            ambient_cooldown_secs: 300,
        }
    }
}

impl Default for ActionsConfig {
    fn default() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        Self {
            auto_open_confidence_threshold: 75,
            allowed_open_roots: vec![
                home.join("Documents"),
                home.join("Downloads"),
                home.join("development"),
            ],
            prefer_obsidian_uri: true,
        }
    }
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            width: 400,
            height: 620,
            start_pinned: true,
            screen_share_safe: false,
            meet_extension_ws_port: 47831,
        }
    }
}

impl MimirConfig {
    pub fn default_data_dir() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Mimir")
    }

    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading config at {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("parsing TOML config at {}", path.display()))?;
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let serialized = toml::to_string_pretty(self)?;
        std::fs::write(path, serialized)?;
        Ok(())
    }

    /// Extracts the current runtime-tunable audio/VAD/STT parameters.
    pub fn runtime_audio_tuning(&self) -> RuntimeAudioTuning {
        RuntimeAudioTuning {
            vad_floor_rms: self.audio.vad_floor_rms,
            vad_snr_min: self.audio.vad_snr_min,
            speech_start_threshold: self.audio.speech_start_threshold,
            speech_end_threshold: self.audio.speech_end_threshold,
            speech_start_frames: self.audio.speech_start_frames,
            hangover_silence_ms: self.audio.hangover_silence_ms,
            agc_max_gain: self.stt.agc_max_gain,
            partial_stride_ms: self.stt.partial_stride_ms,
        }
        .sanitized()
    }

    /// Writes sanitized runtime audio/VAD/STT tuning values back into `self`.
    pub fn apply_runtime_audio_tuning(&mut self, tuning: &RuntimeAudioTuning) {
        let clean = tuning.sanitized();
        self.audio.vad_floor_rms = clean.vad_floor_rms;
        self.audio.vad_snr_min = clean.vad_snr_min;
        self.audio.speech_start_threshold = clean.speech_start_threshold;
        self.audio.speech_end_threshold = clean.speech_end_threshold;
        self.audio.speech_start_frames = clean.speech_start_frames;
        self.audio.hangover_silence_ms = clean.hangover_silence_ms;
        self.stt.agc_max_gain = clean.agc_max_gain;
        self.stt.partial_stride_ms = clean.partial_stride_ms;
    }

    /// Extracts the current runtime-tunable sliding context window & brain parameters.
    pub fn runtime_brain_tuning(&self) -> RuntimeBrainTuning {
        RuntimeBrainTuning {
            hot_window_max_utterances: self.brain.max_hot_window_utterances,
            hot_window_max_age_secs: self.brain.hot_window_max_age_secs,
            max_context_tokens: self.brain.max_context_tokens,
            recent_episode_summaries_max: self.brain.recent_episode_summaries_max,
            batch_quiet_window_ms: self.brain.batch_quiet_window_ms,
            batch_word_threshold: self.brain.batch_word_threshold,
            batch_max_staleness_ms: self.brain.batch_max_staleness_ms,
            block_coalesce_window_ms: self.brain.block_coalesce_window_ms,
            adhd_reel_min_update_interval_ms: self.brain.adhd_reel_min_update_interval_ms,
            prefetch_cooldown_secs: self.brain.prefetch_cooldown_secs,
            long_term_theme_min_dwell_secs: self.brain.long_term_theme_min_dwell_secs,
            long_term_theme_confirmations: self.brain.long_term_theme_confirmations,
            embedding_drift_threshold_pct: self.brain.embedding_drift_threshold_pct,
        }
        .sanitized()
    }

    /// Writes sanitized runtime brain/context-window tuning values back into `self`.
    pub fn apply_runtime_brain_tuning(&mut self, tuning: &RuntimeBrainTuning) {
        let clean = tuning.sanitized();
        self.brain.max_hot_window_utterances = clean.hot_window_max_utterances;
        self.brain.hot_window_max_age_secs = clean.hot_window_max_age_secs;
        self.brain.max_context_tokens = clean.max_context_tokens;
        self.brain.recent_episode_summaries_max = clean.recent_episode_summaries_max;
        self.brain.batch_quiet_window_ms = clean.batch_quiet_window_ms;
        self.brain.batch_word_threshold = clean.batch_word_threshold;
        self.brain.batch_max_staleness_ms = clean.batch_max_staleness_ms;
        self.brain.block_coalesce_window_ms = clean.block_coalesce_window_ms;
        self.brain.adhd_reel_min_update_interval_ms = clean.adhd_reel_min_update_interval_ms;
        self.brain.prefetch_cooldown_secs = clean.prefetch_cooldown_secs;
        self.brain.long_term_theme_min_dwell_secs = clean.long_term_theme_min_dwell_secs;
        self.brain.long_term_theme_confirmations = clean.long_term_theme_confirmations;
        self.brain.embedding_drift_threshold_pct = clean.embedding_drift_threshold_pct;
    }
}
