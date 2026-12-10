//! Live [`UiSnapshot`] maintenance for the `mimird` daemon (`REQ-IPC-01`,
//! `ADR-009`).
//!
//! [`SnapshotReducer`] folds every `MimirEvent` observed on the daemon
//! `EventBus` into a bounded, always-current [`UiSnapshot`] so a newly attached
//! tray/HUD/CLI client hydrates instantly without replaying event history.
//! The snapshot is built exclusively from already-guarded event payloads
//! (`GuardedText` clones) — no raw STT string can enter it (`REQ-GRD-01`).

use mimir_core::{
    BrainEvent, ContextMode, GuardEvent, GuardedText, MenuBarState, MimirEvent, PauseReason,
    SkillEvent, TranscriptEvent, TranscriptRowSnapshot, UiCommand, UiSnapshot,
};
use std::time::{SystemTime, UNIX_EPOCH};

/// Bounded-history limits for the folded [`UiSnapshot`].
#[derive(Clone, Copy, Debug)]
pub struct SnapshotLimits {
    pub transcript_rows: usize,
    pub interpretations: usize,
    pub context_cards: usize,
    pub skill_pills: usize,
    pub assistant_replies: usize,
    pub shield_notices: usize,
}

impl Default for SnapshotLimits {
    fn default() -> Self {
        Self {
            transcript_rows: 200,
            interpretations: 50,
            context_cards: 20,
            skill_pills: 12,
            assistant_replies: 20,
            shield_notices: 20,
        }
    }
}

/// Pluggable source of truth for daemon-side snapshot hydration.
///
/// By default the daemon folds `EventBus` events itself via
/// [`SnapshotReducer`]; `mimir-app` (v1.1 integration) may instead supply an
/// adapter over its live HUD state model by implementing this trait.
pub trait SnapshotSource: Send + Sync {
    /// Return the current full-fidelity snapshot for client hydration.
    fn current_snapshot(&self) -> UiSnapshot;
}

/// Deterministic `MimirEvent` -> [`UiSnapshot`] fold.
///
/// The reducer is deliberately cheap (no allocation beyond bounded pushes) so
/// the daemon can keep the snapshot live even while zero clients are attached;
/// only *wire emission* is gated on `client_count > 0` (`AC-056`).
pub struct SnapshotReducer {
    snapshot: UiSnapshot,
    limits: SnapshotLimits,
    /// Interaction whose `AssistantStreamDelta`s are accumulating into the last
    /// `assistant_replies` entry.
    streaming_interaction: Option<mimir_core::InteractionId>,
}

impl SnapshotReducer {
    pub fn new() -> Self {
        Self::with_limits(SnapshotLimits::default())
    }

    pub fn with_limits(limits: SnapshotLimits) -> Self {
        Self {
            snapshot: UiSnapshot::default(),
            limits,
            streaming_interaction: None,
        }
    }

    /// The current hydrated snapshot.
    pub fn snapshot(&self) -> &UiSnapshot {
        &self.snapshot
    }

    /// Fold one event into the snapshot, bumping `revision` on every applied
    /// state change.
    pub fn fold(&mut self, event: &MimirEvent) {
        let mut changed = false;
        match event {
            MimirEvent::Audio(audio) => self.fold_audio(audio, &mut changed),
            MimirEvent::Transcript(transcript) => self.fold_transcript(transcript, &mut changed),
            MimirEvent::Guard(guard) => self.fold_guard(guard, &mut changed),
            MimirEvent::ContextChanged(context) => {
                self.snapshot.context = context.clone();
                changed = true;
            }
            MimirEvent::Brain(brain) => self.fold_brain(brain, &mut changed),
            MimirEvent::Skill(skill) => self.fold_skill(skill, &mut changed),
            MimirEvent::MenuBarChanged(state) => {
                self.snapshot.menu_bar_state = *state;
                changed = true;
            }
            MimirEvent::AudioTuningUpdated(tuning) => {
                self.snapshot.audio_tuning = tuning.clone();
                changed = true;
            }
            MimirEvent::BrainTuningUpdated(tuning) => {
                self.snapshot.brain_tuning = tuning.clone();
                changed = true;
            }
            MimirEvent::Ui(command) => self.fold_ui_command(command, &mut changed),
            MimirEvent::Addressing(_) | MimirEvent::ActionExecuted { .. } => {}
        }
        if changed {
            self.snapshot.revision = self.snapshot.revision.saturating_add(1);
            self.snapshot.updated_at_ms = now_unix_ms();
        }
    }

    fn fold_audio(&mut self, audio: &mimir_core::AudioEvent, changed: &mut bool) {
        use mimir_core::AudioEvent;
        match audio {
            AudioEvent::SpeechStarted { .. } => {
                self.snapshot.is_speech_active = true;
                *changed = true;
            }
            AudioEvent::SpeechEnded { .. } => {
                self.snapshot.is_speech_active = false;
                *changed = true;
            }
            AudioEvent::Telemetry { is_speech, .. } => {
                if self.snapshot.is_speech_active != *is_speech {
                    self.snapshot.is_speech_active = *is_speech;
                    *changed = true;
                }
            }
            AudioEvent::DeviceAttached { display_name, .. } => {
                self.snapshot.active_mic_name = display_name.clone();
                *changed = true;
            }
            AudioEvent::CapturePaused { reason } => {
                if *reason == PauseReason::UserPrivacyToggle {
                    self.snapshot.privacy_paused = true;
                    self.snapshot.menu_bar_state = MenuBarState::PausedPrivacy;
                    *changed = true;
                }
            }
            AudioEvent::CaptureResumed { .. } => {
                if self.snapshot.privacy_paused {
                    self.snapshot.privacy_paused = false;
                    self.snapshot.menu_bar_state = MenuBarState::IdleListening;
                    *changed = true;
                }
            }
            AudioEvent::DeviceFallback { active_uid, .. } => {
                // Fallback to the raw device UID until metadata arrives.
                self.snapshot.active_mic_name = active_uid.clone();
                *changed = true;
            }
            AudioEvent::DeviceUnavailable { .. } => {}
            AudioEvent::AudioFrameChunk { .. } | AudioEvent::AudioSegmentScrubbed { .. } => {}
        }
    }

    fn fold_transcript(&mut self, transcript: &TranscriptEvent, changed: &mut bool) {
        match transcript {
            TranscriptEvent::Partial {
                utterance_id, text, ..
            } => {
                self.upsert_transcript_row(utterance_id, text.clone(), true);
                *changed = true;
            }
            TranscriptEvent::Final {
                utterance_id, text, ..
            } => {
                self.upsert_transcript_row(utterance_id, text.clone(), false);
                *changed = true;
            }
            TranscriptEvent::Discarded { utterance_id, .. } => {
                let before = self.snapshot.transcript_rows.len();
                self.snapshot
                    .transcript_rows
                    .retain(|row| row.utterance_id != *utterance_id);
                if self.snapshot.transcript_rows.len() != before {
                    *changed = true;
                }
            }
        }
    }

    fn fold_guard(&mut self, guard: &GuardEvent, changed: &mut bool) {
        if let GuardEvent::SecretRedacted { kinds, .. } = guard {
            let labels: Vec<&str> = kinds.iter().map(|k| k.placeholder()).collect();
            Self::push_bounded(
                &mut self.snapshot.shield_notices,
                format!("Secret redacted: {}", labels.join(" ")),
                self.limits.shield_notices,
            );
            *changed = true;
        }
    }

    fn fold_brain(&mut self, brain: &BrainEvent, changed: &mut bool) {
        match brain {
            BrainEvent::AdhdReelUpdated(reel) => {
                self.snapshot.adhd_reel = reel.clone();
                *changed = true;
            }
            BrainEvent::ConversationStateUpdated(state) => {
                self.snapshot.conversation_state = (**state).clone();
                *changed = true;
            }
            BrainEvent::InterpretationNote { summary, .. } => {
                Self::push_bounded(
                    &mut self.snapshot.interpretations,
                    summary.clone(),
                    self.limits.interpretations,
                );
                *changed = true;
            }
            BrainEvent::ContextItemsSurfaced { items, .. } => {
                for item in items {
                    Self::push_bounded(
                        &mut self.snapshot.context_cards,
                        item.clone(),
                        self.limits.context_cards,
                    );
                }
                *changed = true;
            }
            BrainEvent::AssistantStreamDelta {
                interaction_id,
                delta_text,
            } => {
                match &self.streaming_interaction {
                    Some(open) if open == interaction_id => {
                        if let Some(last) = self.snapshot.assistant_replies.last_mut() {
                            last.push_str(delta_text);
                        } else {
                            self.snapshot.assistant_replies.push(delta_text.clone());
                        }
                    }
                    _ => {
                        Self::push_bounded(
                            &mut self.snapshot.assistant_replies,
                            delta_text.clone(),
                            self.limits.assistant_replies,
                        );
                        self.streaming_interaction = Some(interaction_id.clone());
                    }
                }
                *changed = true;
            }
            BrainEvent::AssistantResponseComplete {
                interaction_id,
                markdown,
                ..
            } => {
                if self.streaming_interaction.as_ref() == Some(interaction_id) {
                    if let Some(last) = self.snapshot.assistant_replies.last_mut() {
                        *last = markdown.clone();
                    }
                    self.streaming_interaction = None;
                } else {
                    Self::push_bounded(
                        &mut self.snapshot.assistant_replies,
                        markdown.clone(),
                        self.limits.assistant_replies,
                    );
                }
                *changed = true;
            }
            BrainEvent::ClarificationRequested(prompt) => {
                self.snapshot.active_prompt = Some(prompt.clone());
                *changed = true;
            }
            BrainEvent::BatchStarted { .. } | BrainEvent::BlockRefined { .. } => {}
        }
    }

    fn fold_skill(&mut self, skill: &SkillEvent, changed: &mut bool) {
        match skill {
            SkillEvent::SkillMatched { skill_id, .. } => {
                self.upsert_skill_pill(skill_id, "Running…".to_string());
                *changed = true;
            }
            SkillEvent::SkillCompleted {
                skill_id, summary, ..
            } => {
                self.upsert_skill_pill(skill_id, summary.clone());
                *changed = true;
            }
            SkillEvent::SkillSuggested { skill_id, reason } => {
                self.upsert_skill_pill(skill_id, format!("Suggested: {reason}"));
                *changed = true;
            }
        }
    }

    fn fold_ui_command(&mut self, command: &UiCommand, changed: &mut bool) {
        match command {
            UiCommand::SetPrivacyPause { paused } => {
                if self.snapshot.privacy_paused != *paused {
                    self.snapshot.privacy_paused = *paused;
                    self.snapshot.menu_bar_state = if *paused {
                        MenuBarState::PausedPrivacy
                    } else {
                        MenuBarState::IdleListening
                    };
                    *changed = true;
                }
            }
            UiCommand::ResolveUserPrompt { .. } => {
                if self.snapshot.active_prompt.take().is_some() {
                    *changed = true;
                }
            }
            UiCommand::SelectMicrophone { device_uid } => {
                self.snapshot.active_mic_name = device_uid.clone();
                *changed = true;
            }
            _ => {}
        }
    }

    fn upsert_transcript_row(&mut self, utterance_id: &mimir_core::UtteranceId, text: GuardedText, is_partial: bool) {
        let badge = self.speaker_badge();
        if let Some(row) = self
            .snapshot
            .transcript_rows
            .iter_mut()
            .find(|row| row.utterance_id == *utterance_id)
        {
            row.badge = badge;
            row.text = text;
            row.is_partial = is_partial;
        } else {
            Self::push_bounded(
                &mut self.snapshot.transcript_rows,
                TranscriptRowSnapshot {
                    utterance_id: utterance_id.clone(),
                    badge,
                    text,
                    is_partial,
                },
                self.limits.transcript_rows,
            );
        }
    }

    fn upsert_skill_pill(&mut self, skill_id: &str, summary: String) {
        if let Some(pill) = self
            .snapshot
            .skill_pills
            .iter_mut()
            .find(|pill| pill.skill_id == skill_id)
        {
            pill.summary = summary;
        } else {
            Self::push_bounded(
                &mut self.snapshot.skill_pills,
                mimir_core::SkillPillSnapshot {
                    skill_id: skill_id.to_string(),
                    summary,
                },
                self.limits.skill_pills,
            );
        }
    }

    /// Speaker badge derived from the current situational context.
    fn speaker_badge(&self) -> String {
        if self.snapshot.privacy_paused {
            return "You [Paused]".to_string();
        }
        match self.snapshot.context.mode {
            ContextMode::InMeetingMuted => "You [Muted]".to_string(),
            ContextMode::InMeetingUnmuted
            | ContextMode::MeetingUpcoming
            | ContextMode::MeetingWrapUp => "You [Meeting]".to_string(),
            _ => "You".to_string(),
        }
    }

    fn push_bounded<T>(vec: &mut Vec<T>, item: T, limit: usize) {
        vec.push(item);
        if vec.len() > limit {
            let overflow = vec.len() - limit;
            vec.drain(0..overflow);
        }
    }
}

impl Default for SnapshotReducer {
    fn default() -> Self {
        Self::new()
    }
}

impl SnapshotSource for SnapshotReducer {
    fn current_snapshot(&self) -> UiSnapshot {
        self.snapshot().clone()
    }
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mimir_core::{
        AdhdContextReel, BlockRefinementState, ContextItem, EventId, InteractionId, RedactionKind,
        UtteranceId,
    };

    fn guarded(text: &str) -> GuardedText {
        GuardedText::__new_from_speech_guard(text.to_string(), Vec::new())
    }

    #[test]
    fn reducer_starts_from_coherent_idle_defaults() {
        let reducer = SnapshotReducer::new();
        let snap = reducer.snapshot();
        assert_eq!(snap.revision, 0);
        assert_eq!(snap.menu_bar_state, MenuBarState::IdleListening);
        assert!(!snap.privacy_paused);
        assert!(!snap.is_speech_active);
        assert!(snap.transcript_rows.is_empty());
        assert!(snap.active_prompt.is_none());
    }

    #[test]
    fn partial_then_final_upserts_single_row() {
        let mut reducer = SnapshotReducer::new();
        let utt = UtteranceId::new();
        reducer.fold(&MimirEvent::Transcript(TranscriptEvent::Partial {
            utterance_id: utt.clone(),
            text: guarded("push the demo to"),
            confirmed_prefix: guarded("push the demo to"),
            volatile_tail: guarded(""),
            revision: 2,
            emitted_at_ms: 1_000,
        }));
        reducer.fold(&MimirEvent::Transcript(TranscriptEvent::Final {
            utterance_id: utt.clone(),
            text: guarded("push the demo to October 5th"),
            quarantined_secret: false,
            language: "en".to_string(),
            words: Vec::new(),
            started_at_ms: 500,
            ended_at_ms: 2_000,
            audio_path: None,
            engine_id: "parakeet-coreml".to_string(),
            inference_ms: 90,
        }));
        let snap = reducer.snapshot();
        assert_eq!(snap.transcript_rows.len(), 1);
        let row = &snap.transcript_rows[0];
        assert_eq!(row.utterance_id, utt);
        assert_eq!(row.text.as_str(), "push the demo to October 5th");
        assert!(!row.is_partial);
        assert_eq!(row.badge, "You");
        assert!(snap.revision >= 2);
    }

    #[test]
    fn discarded_utterance_removes_row() {
        let mut reducer = SnapshotReducer::new();
        let utt = UtteranceId::new();
        reducer.fold(&MimirEvent::Transcript(TranscriptEvent::Partial {
            utterance_id: utt.clone(),
            text: guarded("um"),
            confirmed_prefix: guarded(""),
            volatile_tail: guarded("um"),
            revision: 0,
            emitted_at_ms: 1_000,
        }));
        assert_eq!(reducer.snapshot().transcript_rows.len(), 1);
        reducer.fold(&MimirEvent::Transcript(TranscriptEvent::Discarded {
            utterance_id: utt,
            reason: mimir_core::DiscardReason::TooShort,
        }));
        assert!(reducer.snapshot().transcript_rows.is_empty());
    }

    #[test]
    fn reels_notes_context_and_skills_fold_with_bounds() {
        let limits = SnapshotLimits {
            interpretations: 5,
            ..SnapshotLimits::default()
        };
        let mut reducer = SnapshotReducer::with_limits(limits);
        let reel = AdhdContextReel {
            right_now: "Discussing Q3 budgets.".to_string(),
            revision: 4,
            ..AdhdContextReel::default()
        };
        reducer.fold(&MimirEvent::Brain(BrainEvent::AdhdReelUpdated(reel.clone())));
        assert_eq!(reducer.snapshot().adhd_reel, reel);

        for i in 0..12 {
            reducer.fold(&MimirEvent::Brain(BrainEvent::InterpretationNote {
                id: EventId::new(),
                timestamp_ms: i,
                utterance_ids: vec![],
                summary: format!("note {i}"),
                extracted_entities: vec![],
                triggered_searches: vec![],
            }));
        }
        let snap = reducer.snapshot();
        assert_eq!(snap.interpretations.len(), 5);
        assert_eq!(snap.interpretations.last().unwrap(), "note 11");

        reducer.fold(&MimirEvent::Brain(BrainEvent::ContextItemsSurfaced {
            topic: "Q3".to_string(),
            utterance_ids: vec![],
            items: vec![ContextItem {
                id: "ctx-1".to_string(),
                source: mimir_core::ContextSource::GoogleCalendar,
                title: "Q3 QBR".to_string(),
                snippet: guarded("Calendar event"),
                updated_at_ms: Some(0),
                relevance_score: 0.9,
                open_target: mimir_core::OpenTarget::None,
                metadata: serde_json::Value::Null,
            }],
        }));
        assert_eq!(reducer.snapshot().context_cards.len(), 1);

        reducer.fold(&MimirEvent::Skill(mimir_core::SkillEvent::SkillMatched {
            utterance_id: None,
            skill_id: "show-me-web-search".to_string(),
            trigger_kind: mimir_core::TriggerKind::VoiceExplicit,
            extracted_query: Some("q3 sheet".to_string()),
        }));
        reducer.fold(&MimirEvent::Skill(mimir_core::SkillEvent::SkillCompleted {
            skill_id: "show-me-web-search".to_string(),
            summary: "Opened search".to_string(),
            action_outcome: None,
        }));
        let snap = reducer.snapshot();
        assert_eq!(snap.skill_pills.len(), 1);
        assert_eq!(snap.skill_pills[0].summary, "Opened search");
    }

    #[test]
    fn assistant_deltas_accumulate_then_complete_replaces() {
        let mut reducer = SnapshotReducer::new();
        let interaction = InteractionId::new();
        for chunk in ["Push", "ing", " it"] {
            reducer.fold(&MimirEvent::Brain(BrainEvent::AssistantStreamDelta {
                interaction_id: interaction.clone(),
                delta_text: chunk.to_string(),
            }));
        }
        let snap = reducer.snapshot();
        assert_eq!(snap.assistant_replies, vec!["Pushing it".to_string()]);

        reducer.fold(&MimirEvent::Brain(BrainEvent::AssistantResponseComplete {
            interaction_id: interaction,
            markdown: "**Pushing it** to October 5th".to_string(),
            citations: vec![],
            proposed_actions: vec![],
        }));
        assert_eq!(
            reducer.snapshot().assistant_replies.last().unwrap(),
            "**Pushing it** to October 5th"
        );
        assert_eq!(reducer.snapshot().assistant_replies.len(), 1);
    }

    #[test]
    fn guard_notices_and_privacy_transitions_fold() {
        let mut reducer = SnapshotReducer::new();
        reducer.fold(&MimirEvent::Guard(GuardEvent::SecretRedacted {
            utterance_id: None,
            kinds: vec![RedactionKind::Password, RedactionKind::PinOrOtp],
            cooldown_armed_ms: Some(5_000),
        }));
        assert_eq!(reducer.snapshot().shield_notices.len(), 1);
        assert!(reducer.snapshot().shield_notices[0].contains("[REDACTED:PASSWORD]"));
        assert!(reducer.snapshot().shield_notices[0].contains("[REDACTED:PIN]"));

        reducer.fold(&MimirEvent::Ui(UiCommand::SetPrivacyPause { paused: true }));
        assert!(reducer.snapshot().privacy_paused);
        assert_eq!(reducer.snapshot().menu_bar_state, MenuBarState::PausedPrivacy);
        // Partial arriving while paused gets the paused badge.
        let utt = UtteranceId::new();
        reducer.fold(&MimirEvent::Transcript(TranscriptEvent::Partial {
            utterance_id: utt,
            text: guarded("hello"),
            confirmed_prefix: guarded(""),
            volatile_tail: guarded("hello"),
            revision: 0,
            emitted_at_ms: 0,
        }));
        assert_eq!(reducer.snapshot().transcript_rows[0].badge, "You [Paused]");

        reducer.fold(&MimirEvent::Ui(UiCommand::SetPrivacyPause { paused: false }));
        assert!(!reducer.snapshot().privacy_paused);
    }

    #[test]
    fn prompt_lifecycle_folds() {
        let mut reducer = SnapshotReducer::new();
        let prompt = mimir_core::UserPromptRequest {
            prompt_id: mimir_core::PromptId::new(),
            title: "Open URL?".to_string(),
            body: "Open https://example.com?".to_string(),
            options: vec![],
            allow_free_text: false,
            timeout_secs: None,
            origin_interaction_id: InteractionId::new(),
        };
        reducer.fold(&MimirEvent::Brain(BrainEvent::ClarificationRequested(
            prompt.clone(),
        )));
        assert_eq!(reducer.snapshot().active_prompt.as_ref(), Some(&prompt));
        reducer.fold(&MimirEvent::Ui(UiCommand::ResolveUserPrompt {
            prompt_id: prompt.prompt_id.clone(),
            selected_option_id: None,
            free_text: None,
        }));
        assert!(reducer.snapshot().active_prompt.is_none());
    }

    #[test]
    fn speech_activity_and_mic_fold() {
        let mut reducer = SnapshotReducer::new();
        reducer.fold(&MimirEvent::Audio(mimir_core::AudioEvent::SpeechStarted {
            utterance_id: UtteranceId::new(),
            started_at_ms: 0,
        }));
        assert!(reducer.snapshot().is_speech_active);
        reducer.fold(&MimirEvent::Audio(mimir_core::AudioEvent::Telemetry {
            rms_db: -50.0,
            vad_probability: 0.1,
            is_speech: false,
        }));
        assert!(!reducer.snapshot().is_speech_active);
        reducer.fold(&MimirEvent::Audio(mimir_core::AudioEvent::DeviceAttached {
            device_uid: "mac- mic".to_string(),
            display_name: "MacBook Pro Mic".to_string(),
            sample_rate: 48_000,
        }));
        assert_eq!(reducer.snapshot().active_mic_name, "MacBook Pro Mic");
        reducer.fold(&MimirEvent::MenuBarChanged(MenuBarState::ActiveSpeech));
        assert_eq!(reducer.snapshot().menu_bar_state, MenuBarState::ActiveSpeech);
    }

    #[test]
    fn block_refined_is_accepted_but_snapshot_only() {
        let mut reducer = SnapshotReducer::new();
        let revision_before = reducer.snapshot().revision;
        reducer.fold(&MimirEvent::Brain(BrainEvent::BlockRefined {
            block_id: "blk-1".to_string(),
            utterance_ids: vec![UtteranceId::new()],
            running_summary: guarded("Refining summary"),
            state: BlockRefinementState::Refining,
            revision: 3,
        }));
        // BlockRefined is streamed to clients as an event; it carries no
        // UiSnapshot-level state, so the snapshot revision is untouched.
        assert_eq!(reducer.snapshot().revision, revision_before);
    }
}
