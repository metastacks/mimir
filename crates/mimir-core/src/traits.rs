use crate::events::{
    ActionOutcome, ActionRequest, ContextItem, ContextQuery, ContextSource, SituationalContext,
    WordTiming,
};
use crate::guard_types::GuardedText;
use crate::ids::UtteranceId;
use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// Raw unguarded STT output strictly internal to `mimir-stt` before passing through `mimir-guard`.
#[derive(Clone, Debug)]
pub struct RawSttOutput {
    pub text: String,
    pub language: String,
    pub words: Vec<WordTiming>,
    pub inference_ms: u32,
}

#[async_trait]
pub trait SttEngine: Send + Sync {
    fn id(&self) -> &str;
    fn supports_streaming(&self) -> bool;
    async fn feed_frame(&self, utterance_id: &UtteranceId, pcm_16k: &[f32]) -> Result<Option<String>>;
    async fn finalize(
        &self,
        utterance_id: &UtteranceId,
        full_pcm_16k: &[f32],
        hint_vocab: &[String],
    ) -> Result<RawSttOutput>;
    /// Unloads model weights / GPU residency sets when idle for at least `idle_timeout_ms`.
    /// Returns `true` if a loaded model was actually released.
    fn unload_if_idle(&self, _now_ms: i64, _idle_timeout_ms: i64) -> bool {
        false
    }
    /// Live-applies runtime STT tuning (AGC gain cap, streaming partial stride).
    fn apply_runtime_tuning(&self, _tuning: &crate::config::RuntimeAudioTuning) {}
}

#[async_trait]
pub trait TtsEngine: Send + Sync {
    fn id(&self) -> &str;
    async fn synthesize_pcm16k(&self, text: &GuardedText) -> Result<Vec<f32>>;
}

#[async_trait]
pub trait ContextProbe: Send + Sync {
    fn id(&self) -> &str;
    async fn poll_context(&self, now_ms: i64) -> Result<PartialContextSignal>;
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PartialContextSignal {
    pub source_id: String,
    pub in_call: Option<bool>,
    pub platform: Option<crate::events::MeetingPlatform>,
    pub mute_state: Option<crate::events::MuteState>,
    pub mute_confidence: Option<crate::events::SignalConfidence>,
    pub meeting_title: Option<String>,
    pub meeting_url: Option<String>,
    pub attendees: Vec<String>,
    pub granola_active: Option<bool>,
    pub granola_meeting_id: Option<String>,
    pub scheduled_end_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LlmTier {
    FastAmbient,
    DeepAction,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LlmRequest {
    pub tier: LlmTier,
    pub system_prompt: String,
    pub user_prompt: GuardedText,
    pub expect_json: bool,
    pub max_output_tokens: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LlmResponse {
    pub content: String,
    pub model_id: String,
    pub input_tokens: u32,
    pub output_tokens: u32,
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    fn id(&self) -> &str;
    fn is_available(&self) -> bool;
    async fn complete(&self, req: &LlmRequest) -> Result<LlmResponse>;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectorHealth {
    Healthy,
    Unconfigured,
    Degraded(String),
}

#[async_trait]
pub trait ContextConnector: Send + Sync {
    fn id(&self) -> &str;
    fn source(&self) -> ContextSource;
    fn is_configured(&self) -> bool;
    async fn health_check(&self) -> ConnectorHealth;
    async fn search(&self, query: &ContextQuery) -> Result<Vec<ContextItem>>;
    async fn fetch_detail(&self, item_id: &str, max_chars: usize) -> Result<GuardedText>;
}

#[async_trait]
pub trait ActionExecutor: Send + Sync {
    async fn execute(&self, req: &ActionRequest) -> Result<ActionOutcome>;
}

/// Platform check used by TTS safety guard so spoken audio never fires on speakers during an unmuted call.
pub fn is_tts_allowed(ctx: &SituationalContext, headphones_confirmed: bool) -> bool {
    match ctx.mode {
        crate::events::ContextMode::InMeetingUnmuted => headphones_confirmed,
        _ => true,
    }
}
