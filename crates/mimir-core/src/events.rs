use crate::guard_types::{GuardedText, RedactionKind};
use crate::ids::{EventId, InteractionId, PromptId, SessionId, UtteranceId};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordingMode {
    VadGatedOpus,
    ContinuousOpus,
    Ephemeral,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PauseReason {
    UserPrivacyToggle,
    SystemSleep,
    NoInputDevice,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum AudioEvent {
    DeviceAttached {
        device_uid: String,
        display_name: String,
        sample_rate: u32,
    },
    DeviceFallback {
        missing_uid: String,
        active_uid: String,
    },
    DeviceUnavailable {
        missing_uid: String,
    },
    CapturePaused {
        reason: PauseReason,
    },
    CaptureResumed {
        device_uid: String,
    },
    SpeechStarted {
        utterance_id: UtteranceId,
        started_at_ms: i64,
    },
    #[serde(skip)]
    AudioFrameChunk {
        utterance_id: UtteranceId,
        seq: u32,
        pcm_16k: Arc<[f32]>,
        timestamp_ms: i64,
    },
    SpeechEnded {
        utterance_id: UtteranceId,
        started_at_ms: i64,
        ended_at_ms: i64,
        audio_path: Option<PathBuf>,
        duration_ms: u32,
    },
    AudioSegmentScrubbed {
        utterance_id: UtteranceId,
        unlinked_path: Option<PathBuf>,
    },
    Telemetry {
        rms_db: f32,
        vad_probability: f32,
        is_speech: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WordTiming {
    pub word: String,
    pub start_ms: u32,
    pub end_ms: u32,
    pub confidence: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiscardReason {
    TooShort,
    HallucinationFiltered,
    Empty,
    QuarantinedSecret,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum TranscriptEvent {
    Partial {
        utterance_id: UtteranceId,
        text: GuardedText,
        emitted_at_ms: i64,
    },
    Final {
        utterance_id: UtteranceId,
        text: GuardedText,
        quarantined_secret: bool,
        language: String,
        words: Vec<WordTiming>,
        started_at_ms: i64,
        ended_at_ms: i64,
        audio_path: Option<PathBuf>,
        engine_id: String,
        inference_ms: u32,
    },
    Discarded {
        utterance_id: UtteranceId,
        reason: DiscardReason,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum GuardEvent {
    SecretRedacted {
        utterance_id: Option<UtteranceId>,
        kinds: Vec<RedactionKind>,
        cooldown_armed_ms: Option<u32>,
    },
    ScrubUtteranceAudio {
        utterance_id: UtteranceId,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MuteState {
    Muted,
    Unmuted,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SignalConfidence {
    Unknown,
    Low,
    Medium,
    High,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MeetingPlatform {
    GoogleMeet,
    Zoom,
    SlackHuddle,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContextMode {
    SoloAmbient,
    MeetingUpcoming,
    InMeetingUnmuted,
    InMeetingMuted,
    MeetingWrapUp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveMeeting {
    pub session_id: SessionId,
    pub title: String,
    pub attendees: Vec<String>,
    pub meeting_url: Option<String>,
    pub platform: MeetingPlatform,
    pub granola_meeting_id: Option<String>,
    pub started_at_ms: i64,
    pub scheduled_end_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SituationalContext {
    pub mode: ContextMode,
    pub active_meeting: Option<ActiveMeeting>,
    pub mute_state: MuteState,
    pub mute_confidence: SignalConfidence,
    pub mute_source: String,
    pub granola_active: bool,
    pub updated_at_ms: i64,
}

impl Default for SituationalContext {
    fn default() -> Self {
        Self {
            mode: ContextMode::SoloAmbient,
            active_meeting: None,
            mute_state: MuteState::Unknown,
            mute_confidence: SignalConfidence::Unknown,
            mute_source: "none".to_string(),
            granola_active: false,
            updated_at_ms: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AddressingClass {
    DirectToMimir,
    UncertainAsk,
    AmbientThought,
    MeetingSpeech,
    SoloSpeech,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AddressingDecision {
    pub utterance_id: UtteranceId,
    pub classification: AddressingClass,
    pub score: f32,
    pub matched_skill_id: Option<String>,
    pub reasons: Vec<String>,
}

/// Pinned bottom ADHD Context Reel (`SPEC-04`, `SPEC-07`, `AC-015`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdhdContextReel {
    pub right_now: String,
    pub where_we_came_from: String,
    pub active_threads: Vec<String>,
    pub context_badge: String,
    pub revision: u64,
    pub updated_at_ms: i64,
}

impl Default for AdhdContextReel {
    fn default() -> Self {
        Self {
            right_now: "Listening quietly in the background.".to_string(),
            where_we_came_from: "Session just started.".to_string(),
            active_threads: Vec::new(),
            context_badge: "Solo · Idle".to_string(),
            revision: 0,
            updated_at_ms: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContextSource {
    Obsidian,
    Gmail,
    GoogleDocs,
    GoogleSheets,
    GoogleCalendar,
    Granola,
    Slmrs,
    Plugin(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpenTarget {
    Url(String),
    LocalFile(PathBuf),
    AppDeepLink(String),
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RetrievalMode {
    AmbientPrefetch,
    DirectUserQuery,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextQuery {
    pub query_text: GuardedText,
    pub entities: Vec<String>,
    pub attendees: Vec<String>,
    pub account_profile: Option<String>,
    pub max_results: usize,
    pub mode: RetrievalMode,
    pub recency_days: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextItem {
    pub id: String,
    pub source: ContextSource,
    pub title: String,
    pub snippet: GuardedText,
    pub updated_at_ms: Option<i64>,
    pub relevance_score: f32,
    pub open_target: OpenTarget,
    pub metadata: serde_json::Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PermissionTier {
    Tier0Read,
    Tier1LocalOpen,
    Tier2Interactive,
    Tier3MutatingBlockedInMvp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionOrigin {
    VerifiedUserSpeech {
        utterance_id: UtteranceId,
        confidence: u8, // 0..=100
    },
    VerifiedUserUiInput,
    UntrustedRetrievedContent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OptionStyle {
    Primary,
    Secondary,
    Dismiss,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptOption {
    pub id: String,
    pub label: String,
    pub style: OptionStyle,
    pub follow_up_action: Option<Box<ActionRequest>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserPromptRequest {
    pub prompt_id: PromptId,
    pub title: String,
    pub body: String,
    pub options: Vec<PromptOption>,
    pub allow_free_text: bool,
    pub timeout_secs: Option<u32>,
    pub origin_interaction_id: InteractionId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionRequest {
    OpenUrl {
        url: String,
        label: String,
        origin: ActionOrigin,
    },
    OpenFile {
        path: PathBuf,
        prefer_obsidian: bool,
        origin: ActionOrigin,
    },
    AskUser(UserPromptRequest),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionOutcome {
    Executed { detail: String },
    AwaitingUserPrompt { prompt_id: PromptId },
    DeniedByPolicy { reason: String },
    Failed { error: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SkillExecutionMode {
    FastAction,
    SpecializedAgent,
    SuggestOnly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    pub voice_triggers: Vec<String>,
    pub execution_mode: SkillExecutionMode,
    pub permission_tier: PermissionTier,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TriggerKind {
    VoiceExplicit,
    AmbientSuggested,
    UiClicked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SkillEvent {
    SkillMatched {
        utterance_id: Option<UtteranceId>,
        skill_id: String,
        trigger_kind: TriggerKind,
        extracted_query: Option<String>,
    },
    SkillCompleted {
        skill_id: String,
        summary: String,
        action_outcome: Option<ActionOutcome>,
    },
    SkillSuggested {
        skill_id: String,
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum BrainEvent {
    BatchStarted {
        utterance_ids: Vec<UtteranceId>,
    },
    InterpretationNote {
        id: EventId,
        timestamp_ms: i64,
        summary: String,
        extracted_entities: Vec<String>,
        triggered_searches: Vec<String>,
    },
    AdhdReelUpdated(AdhdContextReel),
    ContextItemsSurfaced {
        topic: String,
        items: Vec<ContextItem>,
    },
    AssistantStreamDelta {
        interaction_id: InteractionId,
        delta_text: String,
    },
    AssistantResponseComplete {
        interaction_id: InteractionId,
        markdown: String,
        citations: Vec<ContextItem>,
        proposed_actions: Vec<ActionRequest>,
    },
    ClarificationRequested(UserPromptRequest),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MenuBarState {
    IdleListening,
    ActiveSpeech,
    InMeetingUnmuted,
    InMeetingMuted,
    ThinkingOrAction,
    PromptWaiting,
    PausedPrivacy,
    MicError,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UiCommand {
    SetVisibility { open: bool, mini_mode: bool },
    SetPinned { pinned: bool },
    SetPrivacyPause { paused: bool },
    SetScreenShareSafe { enabled: bool },
    SelectMicrophone { device_uid: String },
    SubmitTextPrompt { raw_text: String },
    ResolveUserPrompt {
        prompt_id: PromptId,
        selected_option_id: Option<String>,
        free_text: Option<String>,
    },
    TriggerPushToTalk,
    InvokeSkill {
        skill_id: String,
        query: Option<String>,
    },
    OpenContextTarget(OpenTarget),
    ClearSensitiveCooldown,
    SimulateMeetState {
        in_call: bool,
        muted: Option<bool>,
    },
    SimulateSpokenUtterance {
        raw_speech: String,
    },
    QuitApp,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum MimirEvent {
    Audio(AudioEvent),
    Transcript(TranscriptEvent),
    Guard(GuardEvent),
    ContextChanged(SituationalContext),
    Addressing(AddressingDecision),
    Brain(BrainEvent),
    Skill(SkillEvent),
    ActionExecuted {
        request: ActionRequest,
        outcome: ActionOutcome,
    },
    MenuBarChanged(MenuBarState),
    Ui(UiCommand),
}
