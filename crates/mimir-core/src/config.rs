use crate::events::RecordingMode;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Non-secret user configuration (`SPEC-01`, `SPEC-05`, `AC-019`).
///
/// Invariant: ZERO API keys, OAuth tokens, or passwords are stored in `MimirConfig`.
/// Secrets live exclusively in OS Keychain / encrypted `gws` keyring stores.
#[derive(Clone, Debug, Serialize, Deserialize)]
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
    pub batch_quiet_window_ms: u64,
    pub batch_word_threshold: usize,
    pub batch_max_staleness_ms: u64,
    pub max_hot_window_utterances: usize,
    pub max_context_tokens: usize,
    pub adhd_reel_min_update_interval_ms: i64,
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

impl Default for MimirConfig {
    fn default() -> Self {
        Self {
            audio: AudioConfig::default(),
            stt: SttConfig::default(),
            guard: GuardConfig::default(),
            brain: BrainConfig::default(),
            connectors: ConnectorsConfig::default(),
            actions: ActionsConfig::default(),
            ui: UiConfig::default(),
        }
    }
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            pinned_device_uid: None,
            fallback_device_uids: Vec::new(),
            recording_mode: RecordingMode::VadGatedOpus,
            pre_roll_ms: 3_000,
            hangover_silence_ms: 650,
            max_utterance_ms: 30_000,
            speech_start_threshold: 0.55,
            speech_end_threshold: 0.35,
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
            unload_after_idle_mins: Some(30),
            custom_vocabulary: vec![
                "Mimir".to_string(),
                "Granola".to_string(),
                "Obsidian".to_string(),
                "Dioxus".to_string(),
            ],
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
            ollama_model: "qwen2.5:3b".to_string(),
            batch_quiet_window_ms: 4_000,
            batch_word_threshold: 50,
            batch_max_staleness_ms: 15_000,
            max_hot_window_utterances: 25,
            max_context_tokens: 2_500,
            adhd_reel_min_update_interval_ms: 8_000,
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
            start_pinned: false,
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
}
