use crate::config::{RuntimeAudioTuning, RuntimeBrainTuning};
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
        /// v1.1 (`REQ-STT-05`): Prefix agreed across consecutive `LocalAgreement-2`
        /// windows (or native ANE finalized run). Empty when the engine emits
        /// unstabilized partials (the entire hypothesis then lives in `text`).
        #[serde(default)]
        confirmed_prefix: GuardedText,
        /// v1.1 (`REQ-STT-05`): Mutable trailing hypothesis rendered softer until
        /// settled. Empty when the engine emits unstabilized partials.
        #[serde(default)]
        volatile_tail: GuardedText,
        /// v1.1 (`REQ-STT-05`): Monotonic per-utterance revision counter for
        /// deterministic UI diffing (`0` on unstabilized v1.0 engines).
        #[serde(default)]
        revision: u64,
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

/// Stability phase of the resolved long-term conversation theme (`SPEC-04`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemeStability {
    /// No conversation theme resolved yet (idle / freshly cleared).
    #[default]
    Idle,
    /// Initial theme forming from the first utterance(s) in a session.
    Forming,
    /// Overarching theme stabilized across multiple utterances or batches.
    Anchored,
    /// Divergent short-term speech detected; awaiting confirmation before shifting theme.
    Shifting,
}

/// Dual-horizon conversation state separating immediate tactical focus
/// (**short-term topic**) from the overarching conversational arc
/// (**long-term theme**) (`SPEC-04`, `SPEC-07`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConversationState {
    /// Immediate micro-topic / tactical focus of the most recent speech (<= 14 words).
    pub short_term_topic: String,
    /// Entities active in the immediate short-term focus (bounded <= 5).
    pub short_term_entities: Vec<String>,
    /// Recent short-term topic pivots (oldest first, bounded <= 5).
    pub recent_topics: Vec<String>,
    /// Overarching long-term conversation theme across the sliding window + episodes (<= 14 words).
    pub long_term_theme: String,
    /// Recurring high-weight anchor entities supporting the long-term theme (bounded <= 5).
    pub long_term_anchors: Vec<String>,
    /// Prior overarching themes from earlier in the session (oldest first, bounded <= 5).
    pub prior_themes: Vec<String>,
    /// Candidate theme currently accumulating shift confirmations when `Shifting`.
    pub candidate_theme: Option<String>,
    /// How many consecutive divergent passes have supported `candidate_theme`.
    pub candidate_confirmations: u32,
    /// Current stability phase of `long_term_theme`.
    pub theme_stability: ThemeStability,
    /// Structured conversational intent (e.g. `"debugging"`, `"planning"`, `"deciding"`, `"brainstorming"`, `"question"`, `"casual_aside"`).
    pub conversation_intent: String,
    /// One-sentence abstracted takeaway of what changed, was decided, or is blocked.
    pub key_insight: String,
    /// Model/provider ID that produced the latest state update (e.g. `"gemini-2.5-flash"`, `"ollama:llama3.2:3b"`, `"local-heuristic"`).
    pub active_provider: String,
    /// System-1 cosine similarity (0..=100 percent) between latest speech and anchored long-term theme centroid (when embedding drift is active).
    pub theme_similarity_pct: Option<u8>,
    /// Monotonic revision counter bumped on every conversation-state update.
    pub revision: u64,
    /// Timestamp (ms) when `short_term_topic` last changed.
    pub short_term_updated_at_ms: i64,
    /// Timestamp (ms) when `long_term_theme` was anchored or changed.
    pub long_term_updated_at_ms: i64,
}

impl Default for ConversationState {
    fn default() -> Self {
        Self {
            short_term_topic: "Listening quietly in the background.".to_string(),
            short_term_entities: Vec::new(),
            recent_topics: Vec::new(),
            long_term_theme: "No overarching theme yet".to_string(),
            long_term_anchors: Vec::new(),
            prior_themes: Vec::new(),
            candidate_theme: None,
            candidate_confirmations: 0,
            theme_stability: ThemeStability::Idle,
            conversation_intent: String::new(),
            key_insight: String::new(),
            active_provider: String::new(),
            theme_similarity_pct: None,
            revision: 0,
            short_term_updated_at_ms: 0,
            long_term_updated_at_ms: 0,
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

/// v1.1 (`REQ-BRN-08`, `ADR-010`): Lifecycle of a progressive timeline-block running
/// summary as the statement forms, self-corrects, and settles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockRefinementState {
    /// The block just opened; first-pass summary is being synthesized.
    Forming,
    /// Mid-thought self-correction detected; the summary is being rewritten.
    Refining,
    /// The statement closed and the final summary is locked.
    Settled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum BrainEvent {
    BatchStarted {
        utterance_ids: Vec<UtteranceId>,
    },
    /// v1.1 (`REQ-BRN-08`, `ADR-010`): Progressive running summary displayed in the
    /// top Tinted Inset above a timeline block's transcription; updates cleanly on
    /// mid-thought self-correction as the statement forms, refines, and settles.
    BlockRefined {
        block_id: String,
        /// Chronological anchor: the utterances coalesced into this timeline block.
        utterance_ids: Vec<UtteranceId>,
        /// Re-sanitized through `SpeechGuard` (`REQ-GRD-01`) running summary.
        running_summary: GuardedText,
        state: BlockRefinementState,
        /// Monotonic per-block revision counter for deterministic UI diffing.
        revision: u64,
    },
    InterpretationNote {
        id: EventId,
        timestamp_ms: i64,
        /// v1.1 (`REQ-BRN-08`): Chronological block anchor — the utterances this
        /// note interprets, so the HUD anchors the insight inside the exact
        /// timeline entry it originated from.
        #[serde(default)]
        utterance_ids: Vec<UtteranceId>,
        summary: String,
        extracted_entities: Vec<String>,
        triggered_searches: Vec<String>,
    },
    AdhdReelUpdated(AdhdContextReel),
    /// Dual-horizon conversation state update: immediate short-term topic +
    /// hysteresis-stabilized long-term overarching theme (`SPEC-04`, `SPEC-07`).
    ConversationStateUpdated(Box<ConversationState>),
    ContextItemsSurfaced {
        topic: String,
        /// v1.1 (`REQ-BRN-08`): Chronological block anchor — the utterances whose
        /// mention surfaced these context cards inside their originating block.
        #[serde(default)]
        utterance_ids: Vec<UtteranceId>,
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum UiCommand {
    SetVisibility { open: bool, mini_mode: bool },
    SetPinned { pinned: bool },
    SetPrivacyPause { paused: bool },
    SetScreenShareSafe { enabled: bool },
    SelectMicrophone { device_uid: String },
    /// Live-update acoustic VAD, endpointing, AGC, and streaming-partial tuning
    /// in `mimird` without restarting; when `persist` is `true`, also saves to `config.toml`.
    UpdateAudioTuning {
        tuning: RuntimeAudioTuning,
        persist: bool,
    },
    /// Live-update sliding context window, episode carry-over, batching, block
    /// coalescing, and ADHD reel parameters in `mimird` without restarting;
    /// when `persist` is `true`, also saves to `config.toml`.
    UpdateBrainTuning {
        tuning: RuntimeBrainTuning,
        persist: bool,
    },
    /// Immediately flush the hot sliding window, warm topic/entities, and
    /// carried-over compacted episodes so fresh speech starts with a clean slate.
    ClearContextWindow,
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

/// v1.1 (`ADR-009`, `REQ-IPC-01`, `REQ-ARCH-02`): One row of the bounded live
/// transcript carried inside a [`UiSnapshot`]. Mirrors the HUD's row model while
/// staying portable (no UI framework types) and guarded at the type level.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptRowSnapshot {
    pub utterance_id: UtteranceId,
    /// Speaker badge label (e.g., `You [Muted]`, `You [Meeting]`, `Mimir`).
    pub badge: String,
    /// Guarded finalized/partial text — raw STT strings can never appear here.
    pub text: GuardedText,
    pub is_partial: bool,
}

/// v1.1 (`ADR-009`): A surfaced skill ribbon entry inside a [`UiSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillPillSnapshot {
    pub skill_id: String,
    pub summary: String,
}

/// v1.1 (`ADR-009`, `REQ-IPC-01`, `REQ-ARCH-02`): Full-fidelity, serializable UI
/// state served by the `mimird` daemon over `mimir.sock` so a newly attached
/// tray/HUD/CLI client hydrates instantly without replaying event history.
///
/// Built exclusively from `GuardedText`/guarded events — it crosses a process
/// boundary, so it must never carry raw unscreened STT strings (`REQ-GRD-01`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiSnapshot {
    /// Monotonic snapshot revision, bumped on every applied state change.
    pub revision: u64,
    pub updated_at_ms: i64,
    pub menu_bar_state: MenuBarState,
    pub privacy_paused: bool,
    pub is_speech_active: bool,
    pub active_mic_name: String,
    pub context: SituationalContext,
    pub adhd_reel: AdhdContextReel,
    /// Dual-horizon conversation state (short-term topic + long-term theme).
    #[serde(default)]
    pub conversation_state: ConversationState,
    /// Bounded most-recent transcript rows (oldest first).
    pub transcript_rows: Vec<TranscriptRowSnapshot>,
    /// Bounded recent interpretation feed lines (oldest first).
    pub interpretations: Vec<String>,
    /// Bounded recent surfaced context cards.
    pub context_cards: Vec<ContextItem>,
    /// Bounded recent skill ribbons.
    pub skill_pills: Vec<SkillPillSnapshot>,
    /// Bounded recent assistant reply renderings.
    pub assistant_replies: Vec<String>,
    /// Bounded recent guard shield notices (already redaction-safe labels).
    pub shield_notices: Vec<String>,
    /// Active in-line / floating prompt awaiting user resolution, if any.
    pub active_prompt: Option<UserPromptRequest>,
    /// Active runtime audio/VAD/STT tuning parameters (hydrated across reconnects).
    #[serde(default)]
    pub audio_tuning: RuntimeAudioTuning,
    /// Active runtime sliding context window & brain tuning parameters (hydrated across reconnects).
    #[serde(default)]
    pub brain_tuning: RuntimeBrainTuning,
}

impl Default for UiSnapshot {
    fn default() -> Self {
        Self {
            revision: 0,
            updated_at_ms: 0,
            menu_bar_state: MenuBarState::IdleListening,
            privacy_paused: false,
            is_speech_active: false,
            active_mic_name: "Default Microphone".to_string(),
            context: SituationalContext::default(),
            adhd_reel: AdhdContextReel::default(),
            conversation_state: ConversationState::default(),
            transcript_rows: Vec::new(),
            interpretations: Vec::new(),
            context_cards: Vec::new(),
            skill_pills: Vec::new(),
            assistant_replies: Vec::new(),
            shield_notices: Vec::new(),
            active_prompt: None,
            audio_tuning: RuntimeAudioTuning::default(),
            brain_tuning: RuntimeBrainTuning::default(),
        }
    }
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
    /// Emitted by `mimird` whenever live audio/VAD/STT tuning parameters are loaded or updated.
    AudioTuningUpdated(RuntimeAudioTuning),
    /// Emitted by `mimird` whenever live sliding-window & brain tuning parameters are loaded or updated.
    BrainTuningUpdated(RuntimeBrainTuning),
    Ui(UiCommand),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v1.0 wire-format `TranscriptEvent::Partial` JSON (no `v1.1` fields) must
    /// deserialize into the extended variant via `#[serde(default)]` — 100%
    /// backward compatibility (`SPEC-12`, Track `E0`).
    #[test]
    fn partial_deserializes_v1_0_wire_format() {
        let legacy = serde_json::json!({
            "Partial": {
                "utterance_id": UtteranceId::new().as_str(),
                "text": { "sanitized": "Mimir, show me the Q3 sheet.", "redactions": [] },
                "emitted_at_ms": 1_000
            }
        });
        let evt: TranscriptEvent =
            serde_json::from_value(legacy).expect("legacy v1.0 Partial JSON must deserialize");
        let TranscriptEvent::Partial {
            confirmed_prefix,
            volatile_tail,
            revision,
            text,
            ..
        } = evt
        else {
            panic!("expected Partial");
        };
        assert_eq!(text.as_str(), "Mimir, show me the Q3 sheet.");
        assert_eq!(confirmed_prefix.as_str(), "");
        assert_eq!(volatile_tail.as_str(), "");
        assert_eq!(revision, 0);
    }

    /// v1.0 wire-format `BrainEvent::InterpretationNote` / `ContextItemsSurfaced`
    /// (no `utterance_ids`) must deserialize with an empty anchor.
    #[test]
    fn brain_events_deserialize_v1_0_wire_format() {
        let legacy_note = serde_json::json!({
            "InterpretationNote": {
                "id": EventId::new().as_str(),
                "timestamp_ms": 1_000,
                "summary": "Topic shifted -> Q3 Budget Spreadsheet",
                "extracted_entities": ["Panther Lake"],
                "triggered_searches": []
            }
        });
        let note: BrainEvent =
            serde_json::from_value(legacy_note).expect("legacy v1.0 InterpretationNote JSON");
        match note {
            BrainEvent::InterpretationNote {
                utterance_ids,
                summary,
                ..
            } => {
                assert!(utterance_ids.is_empty());
                assert_eq!(summary, "Topic shifted -> Q3 Budget Spreadsheet");
            }
            other => panic!("expected InterpretationNote, got {other:?}"),
        }

        let legacy_ctx = serde_json::json!({
            "ContextItemsSurfaced": {
                "topic": "Panther Lake QBR",
                "items": []
            }
        });
        let ctx: BrainEvent =
            serde_json::from_value(legacy_ctx).expect("legacy v1.0 ContextItemsSurfaced JSON");
        match ctx {
            BrainEvent::ContextItemsSurfaced { utterance_ids, .. } => {
                assert!(utterance_ids.is_empty());
            }
            other => panic!("expected ContextItemsSurfaced, got {other:?}"),
        }
    }

    /// The `v1.1` `BlockRefined` event round-trips with its guarded summary and
    /// monotonic state machine.
    #[test]
    fn block_refined_round_trips() {
        let ev = BrainEvent::BlockRefined {
            block_id: "blk-1".to_string(),
            utterance_ids: vec![UtteranceId::new()],
            running_summary: GuardedText::__new_from_speech_guard(
                "Pushing the demo to October 5th".to_string(),
                Vec::new(),
            ),
            state: BlockRefinementState::Refining,
            revision: 3,
        };
        let json = serde_json::to_string(&ev).expect("serialize BlockRefined");
        let back: BrainEvent = serde_json::from_str(&json).expect("deserialize BlockRefined");
        assert_eq!(back, ev);
        assert_ne!(BlockRefinementState::Forming, BlockRefinementState::Settled);
    }

    /// `UiSnapshot` (the `v1.1` `mimird` hydration frame) round-trips through JSON
    /// and defaults to a coherent idle state.
    #[test]
    fn ui_snapshot_round_trips_and_defaults() {
        let snap = UiSnapshot::default();
        assert_eq!(snap.menu_bar_state, MenuBarState::IdleListening);
        assert!(snap.transcript_rows.is_empty());
        assert!(!snap.privacy_paused);
        let json = serde_json::to_string(&snap).expect("serialize UiSnapshot");
        let back: UiSnapshot = serde_json::from_str(&json).expect("deserialize UiSnapshot");
        assert_eq!(back, snap);
    }
}
