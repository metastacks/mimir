//! `mimir-ui`: Dioxus 0.7 menu bar icon state machine (`tray-icon`/`muda`),
//! top-right Popover HUD with the v1.1 **Option D Timeline Rail** (unified
//! chronological statement blocks, Tinted Inset running summaries, and Soft
//! De-Blur word-level diffing), interactive `AskUser` prompt card, Mini-Mode,
//! Screen-Share Safe Mode, and the pinned bottom **ADHD Context Reel**
//! (`SPEC-07`, `ADR-001`, `ADR-010`, `AC-023`–`AC-026`, `AC-040`–`AC-044`).

pub mod timeline;

pub use timeline::{
    diff_word_spans, format_gutter_timestamp, tokenize, BlockSummary, RenderFrameGate,
    TimelineBlock, TimelineMode, TokenClass, BLOCK_COALESCE_WINDOW_MS, MAX_TIMELINE_BLOCKS,
    RENDER_FRAME_INTERVAL_MS, SOFT_DEBLUR_CSS, TIMELINE_GUTTER_WIDTH_PX, TIMELINE_RAIL_WIDTH_PX,
};

#[cfg(feature = "desktop-shell")]
use dioxus::desktop::tao::dpi::{LogicalPosition, LogicalSize};
#[cfg(feature = "desktop-shell")]
use dioxus::desktop::tao::event::{Event, WindowEvent};
#[cfg(feature = "desktop-shell")]
use dioxus::desktop::trayicon::menu::{Menu, MenuItem, PredefinedMenuItem};
#[cfg(feature = "desktop-shell")]
use dioxus::desktop::trayicon::{init_tray_icon, use_tray_icon, Icon};
#[cfg(feature = "desktop-shell")]
use dioxus::desktop::{
    use_global_shortcut, use_muda_event_handler, use_tray_menu_event_handler, use_window,
    use_wry_event_handler, Config, HotKeyState, WindowBuilder, WindowCloseBehaviour,
};
#[cfg(feature = "desktop-shell")]
use dioxus::prelude::*;
use mimir_core::{
    AddressingClass, AdhdContextReel, AudioEvent, BrainEvent, ContextMode, ConversationState,
    EventBus, EventId, GuardEvent, GuardedText, InteractionId, MenuBarState, MimirEvent,
    RedactionKind, RuntimeAudioTuning, RuntimeBrainTuning, SituationalContext, SkillEvent,
    TranscriptEvent, UiCommand, UiSnapshot, UserPromptRequest, UtteranceId,
};
#[cfg(feature = "desktop-shell")]
use mimir_core::MuteState;
#[cfg(any(feature = "desktop-shell", test))]
use mimir_core::ThemeStability;
use std::collections::VecDeque;

#[derive(Clone, Debug, PartialEq)]
pub struct SkillPillRow {
    pub skill_id: String,
    pub summary: String,
}

/// Returns the compact localized version + build + timestamp label shown beside
/// the macOS menu bar icon (`SPEC-07`), e.g. `"v1.1.0+76 · Dec 9 8:35 PM"`.
pub fn menubar_build_label() -> String {
    mimir_core::current_build_info().menubar_label()
}

/// Returns the localized version + build + timestamp label shown in the HUD
/// header (`SPEC-07`), e.g. `"v1.1.0+76 · Dec 9, 2026 8:35 PM"`.
pub fn hud_build_label() -> String {
    mimir_core::current_build_info().hud_label()
}

/// Testable reactive UI model enforcing partial-to-final continuity (`AC-024`),
/// pinned ADHD Context Reel state, visibility gating (`AC-026`), and the v1.1
/// Option D Timeline Rail with Tinted Inset running summaries, Soft De-Blur
/// word diffing, and smart auto-scroll (`AC-040`–`AC-043`).
#[derive(Clone, Debug)]
pub struct HudStateModel {
    pub visible: bool,
    pub pinned: bool,
    pub mini_mode: bool,
    pub privacy_paused: bool,
    pub screen_share_safe: bool,
    pub show_breadcrumbs: bool,
    pub menu_bar_state: MenuBarState,
    pub active_mic_name: String,
    pub rms_bars: [f32; 7],
    pub last_rms_db: f32,
    pub last_vad_prob: f32,
    pub is_speech_active: bool,
    pub audio_tuning: RuntimeAudioTuning,
    pub brain_tuning: RuntimeBrainTuning,
    pub context: SituationalContext,
    /// v1.1 Option D Timeline Rail (`REQ-UI-09`): the single chronological
    /// Zone 2 stream — coalesced statement blocks, newest last.
    pub timeline: VecDeque<TimelineBlock>,
    /// Flat recent skill ribbons (`mimir-harness` assertion surface).
    pub skill_pills: VecDeque<SkillPillRow>,
    pub shield_notices: VecDeque<String>,
    pub active_prompt: Option<UserPromptRequest>,
    pub adhd_reel: AdhdContextReel,
    pub conversation_state: ConversationState,
    pub breadcrumb_history: VecDeque<String>,
    /// v1.1 (`REQ-UI-10`, `AC-042`): coalesced render frame gate (`<= 20 Hz`).
    pub render_gate: RenderFrameGate,
    /// Render frames actually driven — only advances while visible, so a hidden
    /// HUD drives exactly `0` frames (`AC-026`).
    pub render_revision: u64,
    /// v1.1 (`REQ-UI-12`): smart auto-scroll state — `true` pins Zone 2 to the
    /// live edge; scrolling up releases it until "Jump to live".
    pub follow_live_edge: bool,
    /// Recent addressing classifications for `To Mimir` / `Skill` rail-mode
    /// reclassification (bounded, newest last).
    pub addressing_log: Vec<(UtteranceId, AddressingClass)>,
    /// Monotonic counter for UI-created block ids pending brain `BlockRefined`
    /// adoption.
    pub ui_block_seq: u64,
    /// Most recent event timestamp observed (drives the render frame gate for
    /// anchorless events).
    pub last_event_ms: i64,
}

impl Default for HudStateModel {
    fn default() -> Self {
        Self {
            visible: false,
            pinned: false,
            mini_mode: false,
            privacy_paused: false,
            screen_share_safe: false,
            show_breadcrumbs: false,
            menu_bar_state: MenuBarState::IdleListening,
            active_mic_name: "Default Microphone".to_string(),
            rms_bars: [0.12; 7],
            last_rms_db: -60.0,
            last_vad_prob: 0.0,
            is_speech_active: false,
            audio_tuning: RuntimeAudioTuning::default(),
            brain_tuning: RuntimeBrainTuning::default(),
            context: SituationalContext::default(),
            timeline: VecDeque::new(),
            skill_pills: VecDeque::new(),
            shield_notices: VecDeque::new(),
            active_prompt: None,
            adhd_reel: AdhdContextReel::default(),
            conversation_state: ConversationState::default(),
            breadcrumb_history: VecDeque::new(),
            render_gate: RenderFrameGate::default(),
            render_revision: 0,
            follow_live_edge: true,
            addressing_log: Vec::new(),
            ui_block_seq: 0,
            last_event_ms: 0,
        }
    }
}

impl HudStateModel {
    pub fn apply_event(&mut self, event: MimirEvent) {
        match event {
            MimirEvent::Audio(ae) => match ae {
                AudioEvent::DeviceAttached { display_name, .. } => {
                    self.active_mic_name = display_name;
                    self.recompute_menubar_state();
                }
                AudioEvent::DeviceFallback { active_uid, .. } => {
                    self.active_mic_name = format!("{active_uid} (Fallback)");
                    self.recompute_menubar_state();
                }
                AudioEvent::DeviceUnavailable { .. } => {
                    self.menu_bar_state = MenuBarState::MicError;
                }
                AudioEvent::CapturePaused { .. } => {
                    self.privacy_paused = true;
                    self.menu_bar_state = MenuBarState::PausedPrivacy;
                }
                AudioEvent::CaptureResumed { .. } => {
                    self.privacy_paused = false;
                    self.recompute_menubar_state();
                }
                AudioEvent::SpeechStarted { .. } => {
                    self.is_speech_active = true;
                    self.recompute_menubar_state();
                }
                AudioEvent::SpeechEnded { .. } => {
                    self.is_speech_active = false;
                    self.recompute_menubar_state();
                }
                AudioEvent::Telemetry {
                    rms_db,
                    vad_probability,
                    is_speech,
                } => {
                    // Ignore any stray telemetry if HUD is hidden (`AC-026`).
                    if !self.visible {
                        return;
                    }
                    self.last_rms_db = rms_db;
                    self.last_vad_prob = vad_probability;
                    self.is_speech_active = is_speech;
                    let norm = ((rms_db + 60.0) / 55.0).clamp(0.08, 1.0);
                    self.rms_bars.rotate_left(1);
                    self.rms_bars[6] = norm;
                }
                _ => {}
            },
            MimirEvent::Transcript(te) => match te {
                TranscriptEvent::Partial {
                    utterance_id,
                    text,
                    confirmed_prefix,
                    revision,
                    emitted_at_ms,
                    ..
                } => {
                    self.apply_transcript(
                        utterance_id,
                        &text,
                        Some(&confirmed_prefix),
                        revision,
                        true,
                        emitted_at_ms,
                    );
                }
                TranscriptEvent::Final {
                    utterance_id,
                    text,
                    ended_at_ms,
                    ..
                } => {
                    self.apply_transcript(utterance_id, &text, None, 0, false, ended_at_ms);
                }
                TranscriptEvent::Discarded { utterance_id, .. } => {
                    self.remove_utterance(&utterance_id);
                }
            },
            MimirEvent::Guard(GuardEvent::SecretRedacted { utterance_id, kinds, .. }) => {
                let label = kinds
                    .first()
                    .copied()
                    .unwrap_or(RedactionKind::CustomRule)
                    .placeholder();
                self.shield_notices.push_back(format!(
                    "Redacted sensitive speech ({label}) — kept off cloud & disk."
                ));
                while self.shield_notices.len() > 4 {
                    self.shield_notices.pop_front();
                }
                // v1.1 (`REQ-UI-11`): anchor a `[REDACTED:*]` guard pill inside
                // the originating timeline block.
                let anchor_idx = utterance_id
                    .as_ref()
                    .and_then(|uid| self.find_utterance(uid).map(|(bi, _)| bi))
                    .or_else(|| self.timeline.len().checked_sub(1));
                if let Some(bi) = anchor_idx {
                    self.timeline[bi].push_redaction_pill(label.to_string());
                    self.advance_render(self.last_event_ms);
                }
            }
            MimirEvent::ContextChanged(ctx) => {
                self.context = ctx;
                self.note_event_time(self.context.updated_at_ms);
                self.recompute_menubar_state();
            }
            // v1.1 (`REQ-UI-09`): rail-mode reclassification for direct requests
            // and skill invocations once the addressing decision lands.
            MimirEvent::Addressing(dec) => {
                self.addressing_log
                    .push((dec.utterance_id.clone(), dec.classification));
                while self.addressing_log.len() > 256 {
                    self.addressing_log.remove(0);
                }
                if let Some((bi, _)) = self.find_utterance(&dec.utterance_id) {
                    let block = &mut self.timeline[bi];
                    if dec.matched_skill_id.is_some() {
                        block.mode = TimelineMode::Skill;
                    } else if dec.classification == AddressingClass::DirectToMimir {
                        block.mode = TimelineMode::ToMimir;
                    }
                }
            }
            MimirEvent::Brain(be) => match be {
                BrainEvent::BlockRefined {
                    block_id,
                    utterance_ids,
                    running_summary,
                    state,
                    revision,
                } => {
                    // v1.1 (`REQ-BRN-08`): progressive Tinted Inset refresh,
                    // anchored to the block the coalesced utterances live in.
                    let at = self.last_event_ms;
                    let idx = self.ensure_block_for_anchor(Some(&block_id), &utterance_ids, at);
                    let block = &mut self.timeline[idx];
                    if at > block.last_activity_ms {
                        block.last_activity_ms = at;
                    }
                    block.summary = Some(BlockSummary {
                        text: running_summary.as_str().to_string(),
                        state,
                        revision,
                    });
                    self.advance_render(at);
                }
                BrainEvent::InterpretationNote {
                    utterance_ids,
                    summary,
                    ..
                } => {
                    let at = self.last_event_ms;
                    let idx = self.ensure_block_for_anchor(None, &utterance_ids, at);
                    self.timeline[idx].push_note(summary);
                    self.advance_render(at);
                }
                BrainEvent::AdhdReelUpdated(reel) => {
                    self.note_event_time(reel.updated_at_ms);
                    if !reel.where_we_came_from.is_empty()
                        && self.breadcrumb_history.back() != Some(&reel.where_we_came_from)
                    {
                        self.breadcrumb_history
                            .push_back(reel.where_we_came_from.clone());
                        while self.breadcrumb_history.len() > 5 {
                            self.breadcrumb_history.pop_front();
                        }
                    }
                    self.adhd_reel = reel;
                }
                BrainEvent::ConversationStateUpdated(state) => {
                    self.conversation_state = *state;
                }
                BrainEvent::ContextItemsSurfaced {
                    utterance_ids,
                    items,
                    ..
                } => {
                    // v1.1 (`REQ-UI-11`): context chips anchored inside the
                    // block whose utterances surfaced them.
                    let at = self.last_event_ms;
                    let idx = self.ensure_block_for_anchor(None, &utterance_ids, at);
                    self.timeline[idx].push_chips(items);
                    self.advance_render(at);
                }
                BrainEvent::AssistantStreamDelta {
                    interaction_id,
                    delta_text,
                } => {
                    // v1.1 (`REQ-UI-11`, `AC-043`): stream the reply in-place
                    // inside its originating block.
                    let at = self.last_event_ms;
                    let idx = self
                        .block_for_interaction(&interaction_id)
                        .or_else(|| self.recent_direct_block_index())
                        .unwrap_or_else(|| self.open_block(TimelineMode::ToMimir, at));
                    let block = &mut self.timeline[idx];
                    if !matches!(block.mode, TimelineMode::ToMimir | TimelineMode::Skill) {
                        // Assistant replies only follow direct requests.
                        block.mode = TimelineMode::ToMimir;
                    }
                    block.stream_delta(interaction_id, &delta_text);
                    if at > block.last_activity_ms {
                        block.last_activity_ms = at;
                    }
                    self.advance_render(at);
                }
                BrainEvent::AssistantResponseComplete {
                    interaction_id,
                    markdown,
                    ..
                } => {
                    let at = self.last_event_ms;
                    let idx = self
                        .block_for_interaction(&interaction_id)
                        .or_else(|| self.recent_direct_block_index())
                        .unwrap_or_else(|| self.open_block(TimelineMode::ToMimir, at));
                    let block = &mut self.timeline[idx];
                    block.complete_reply(interaction_id, &markdown);
                    if at > block.last_activity_ms {
                        block.last_activity_ms = at;
                    }
                    self.advance_render(at);
                }
                BrainEvent::ClarificationRequested(prompt) => {
                    self.active_prompt = Some(prompt);
                    self.recompute_menubar_state();
                }
                BrainEvent::BatchStarted { .. } => {}
            },
            MimirEvent::Skill(SkillEvent::SkillCompleted {
                skill_id, summary, ..
            }) => {
                self.skill_pills.push_back(SkillPillRow {
                    skill_id: skill_id.clone(),
                    summary: summary.clone(),
                });
                while self.skill_pills.len() > 15 {
                    self.skill_pills.pop_front();
                }
                // v1.1 (`REQ-UI-11`): skill ribbon anchored inside the living
                // (or most recent direct) block.
                let at = self.last_event_ms;
                let anchored = self
                    .recent_direct_block_index()
                    .or_else(|| self.timeline.len().checked_sub(1));
                let idx = match anchored {
                    Some(i) => i,
                    None => self.open_block(TimelineMode::Skill, at),
                };
                self.timeline[idx].push_skill_ribbon(skill_id, summary);
                self.advance_render(at);
            }
            MimirEvent::Ui(cmd) => match cmd {
                UiCommand::SetVisibility { open, mini_mode } => {
                    self.visible = open;
                    self.mini_mode = mini_mode;
                }
                UiCommand::SetPinned { pinned } => {
                    self.pinned = pinned;
                }
                UiCommand::SetPrivacyPause { paused } => {
                    self.privacy_paused = paused;
                    self.recompute_menubar_state();
                }
                UiCommand::SetScreenShareSafe { enabled } => {
                    self.screen_share_safe = enabled;
                }
                UiCommand::ResolveUserPrompt { .. } => {
                    self.active_prompt = None;
                    self.recompute_menubar_state();
                }
                UiCommand::UpdateAudioTuning { tuning, .. } => {
                    self.audio_tuning = tuning.sanitized();
                }
                UiCommand::UpdateBrainTuning { tuning, .. } => {
                    self.brain_tuning = tuning.sanitized();
                }
                _ => {}
            },
            MimirEvent::AudioTuningUpdated(tuning) => {
                self.audio_tuning = tuning.sanitized();
            }
            MimirEvent::BrainTuningUpdated(tuning) => {
                self.brain_tuning = tuning.sanitized();
            }
            _ => {}
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // v1.1 Option D Timeline Rail model (`REQ-UI-09`–`REQ-UI-12`)
    // ─────────────────────────────────────────────────────────────────────────

    /// Tracks the newest event timestamp so anchorless events (e.g.
    /// `BlockRefined`) can still drive the render frame gate.
    fn note_event_time(&mut self, at_ms: i64) {
        if at_ms > self.last_event_ms {
            self.last_event_ms = at_ms;
        }
    }

    /// Advances one coalesced render frame — only while visible, at most one
    /// per [`RENDER_FRAME_INTERVAL_MS`] (`<= 20 Hz`, `AC-026` + `AC-042`).
    fn advance_render(&mut self, at_ms: i64) {
        if self.visible && self.render_gate.admit(at_ms) {
            self.render_revision += 1;
        }
    }

    /// Render frames driven so far (always `0` while hidden).
    pub fn render_frames(&self) -> u64 {
        self.render_gate.frames()
    }

    /// v1.1 (`REQ-UI-12`): the user wheeled/scrolled away from the live edge —
    /// release smart auto-scroll and reveal the "Jump to live" cue.
    pub fn note_user_scrolled_up(&mut self) {
        self.follow_live_edge = false;
    }

    /// v1.1 (`REQ-UI-12`): re-pin Zone 2 to the live edge.
    pub fn jump_to_live(&mut self) {
        self.follow_live_edge = true;
    }

    /// v1.1 (`ADR-009`, `REQ-IPC-02`, `AC-057`): Hydrate the HUD model directly
    /// from the `mimird` daemon's `UiSnapshot` on attach/restart so reopening
    /// the ephemeral client immediately shows the live mic, context, shield
    /// notices, transcript timeline, notes, context cards, and replies.
    pub fn hydrate_from_snapshot(&mut self, snap: &UiSnapshot) {
        self.context = snap.context.clone();
        if !snap.active_mic_name.is_empty() {
            self.active_mic_name = snap.active_mic_name.clone();
        }
        self.privacy_paused = snap.privacy_paused;
        self.is_speech_active = snap.is_speech_active;
        self.audio_tuning = snap.audio_tuning.sanitized();
        self.brain_tuning = snap.brain_tuning.sanitized();
        self.adhd_reel = snap.adhd_reel.clone();
        self.conversation_state = snap.conversation_state.clone();
        self.active_prompt = snap.active_prompt.clone();

        self.shield_notices.clear();
        for notice in &snap.shield_notices {
            self.shield_notices.push_back(notice.clone());
        }

        self.skill_pills.clear();
        for pill in &snap.skill_pills {
            self.skill_pills.push_back(SkillPillRow {
                skill_id: pill.skill_id.clone(),
                summary: pill.summary.clone(),
            });
        }

        let base_ts = snap.updated_at_ms.max(1);
        for (idx, row) in snap.transcript_rows.iter().enumerate() {
            let ts = base_ts.saturating_sub(((snap.transcript_rows.len() - idx) as i64) * 500);
            if row.is_partial {
                self.apply_event(MimirEvent::Transcript(TranscriptEvent::Partial {
                    utterance_id: row.utterance_id.clone(),
                    text: row.text.clone(),
                    confirmed_prefix: GuardedText::default(),
                    volatile_tail: row.text.clone(),
                    revision: 1,
                    emitted_at_ms: ts,
                }));
            } else {
                self.apply_event(MimirEvent::Transcript(TranscriptEvent::Final {
                    utterance_id: row.utterance_id.clone(),
                    text: row.text.clone(),
                    quarantined_secret: row.text.has_redactions(),
                    language: "en".to_string(),
                    words: Vec::new(),
                    started_at_ms: ts,
                    ended_at_ms: ts,
                    audio_path: None,
                    engine_id: "hydrated-snapshot".to_string(),
                    inference_ms: 0,
                }));
            }
        }

        for note in &snap.interpretations {
            self.apply_event(MimirEvent::Brain(BrainEvent::InterpretationNote {
                id: EventId::new(),
                timestamp_ms: base_ts,
                utterance_ids: Vec::new(),
                summary: note.clone(),
                extracted_entities: Vec::new(),
                triggered_searches: Vec::new(),
            }));
        }

        if !snap.context_cards.is_empty() {
            self.apply_event(MimirEvent::Brain(BrainEvent::ContextItemsSurfaced {
                topic: "Hydrated".to_string(),
                utterance_ids: Vec::new(),
                items: snap.context_cards.clone(),
            }));
        }

        for reply in &snap.assistant_replies {
            self.apply_event(MimirEvent::Brain(BrainEvent::AssistantResponseComplete {
                interaction_id: InteractionId::new(),
                markdown: reply.clone(),
                citations: Vec::new(),
                proposed_actions: Vec::new(),
            }));
        }

        self.recompute_menubar_state();
    }

    /// Rail mode for a freshly arriving utterance: context-derived, upgraded to
    /// `To Mimir` when its addressing classification is already known.
    fn utterance_mode(&self, utterance_id: &UtteranceId) -> TimelineMode {
        if let Some((_, class)) = self
            .addressing_log
            .iter()
            .rev()
            .find(|(id, _)| id == utterance_id)
        {
            if *class == AddressingClass::DirectToMimir {
                return TimelineMode::ToMimir;
            }
        }
        TimelineMode::from_context(self.context.mode)
    }

    /// Locates an utterance row on the rail (newest blocks first).
    fn find_utterance(&self, utterance_id: &UtteranceId) -> Option<(usize, usize)> {
        self.timeline
            .iter()
            .enumerate()
            .rev()
            .find_map(|(bi, b)| {
                b.utterances
                    .iter()
                    .position(|u| &u.utterance_id == utterance_id)
                    .map(|ui| (bi, ui))
            })
    }

    fn block_index_by_id(&self, block_id: &str) -> Option<usize> {
        self.timeline.iter().rposition(|b| b.block_id == block_id)
    }

    /// Newest block containing any of the anchor utterances.
    fn block_index_for_anchors(&self, anchors: &[UtteranceId]) -> Option<usize> {
        self.timeline
            .iter()
            .enumerate()
            .rev()
            .find(|(_, b)| {
                anchors
                    .iter()
                    .any(|a| b.utterances.iter().any(|u| u.utterance_id == *a))
            })
            .map(|(i, _)| i)
    }

    /// Index of the block currently accepting coalescing utterances of `mode`.
    fn live_block_index(&self, mode: TimelineMode, at_ms: i64) -> Option<usize> {
        match self.timeline.back() {
            Some(b) if b.is_live(mode, at_ms) => Some(self.timeline.len() - 1),
            _ => None,
        }
    }

    /// Opens a fresh block on the rail (bounded history, newest last).
    fn open_block(&mut self, mode: TimelineMode, at_ms: i64) -> usize {
        self.ui_block_seq += 1;
        let block_id = format!("ui-{:06}", self.ui_block_seq);
        self.timeline
            .push_back(TimelineBlock::new(block_id, mode, at_ms));
        while self.timeline.len() > MAX_TIMELINE_BLOCKS {
            self.timeline.pop_front();
        }
        self.timeline.len() - 1
    }

    /// Finds (or opens) the block hosting an anchored brain event, adopting the
    /// brain's `block_id` when the block was created UI-side from transcript
    /// events first (`REQ-BRN-08` chronology).
    fn ensure_block_for_anchor(
        &mut self,
        block_id: Option<&str>,
        anchors: &[UtteranceId],
        at_ms: i64,
    ) -> usize {
        if let Some(bid) = block_id {
            if let Some(idx) = self.block_index_by_id(bid) {
                return idx;
            }
        }
        if let Some(idx) = self.block_index_for_anchors(anchors) {
            if let Some(bid) = block_id {
                self.timeline[idx].block_id = bid.to_string();
            }
            return idx;
        }
        let mode = match anchors.first().and_then(|a| {
            self.addressing_log
                .iter()
                .rev()
                .find(|(id, _)| id == a)
                .map(|(_, c)| *c)
        }) {
            Some(AddressingClass::DirectToMimir) => TimelineMode::ToMimir,
            _ => TimelineMode::from_context(self.context.mode),
        };
        if let Some(idx) = self.live_block_index(mode, at_ms) {
            if let Some(bid) = block_id {
                self.timeline[idx].block_id = bid.to_string();
            }
            return idx;
        }
        let idx = self.open_block(mode, at_ms);
        if let Some(bid) = block_id {
            self.timeline[idx].block_id = bid.to_string();
        }
        idx
    }

    /// Newest block already streaming this interaction's reply.
    fn block_for_interaction(&self, interaction_id: &InteractionId) -> Option<usize> {
        self.timeline
            .iter()
            .enumerate()
            .rev()
            .find(|(_, b)| {
                b.assistant_replies
                    .iter()
                    .any(|r| r.interaction_id == *interaction_id)
            })
            .map(|(i, _)| i)
    }

    /// Newest `To Mimir` / `Skill` block (assistant replies anchor there).
    fn recent_direct_block_index(&self) -> Option<usize> {
        self.timeline
            .iter()
            .enumerate()
            .rev()
            .find(|(_, b)| matches!(b.mode, TimelineMode::ToMimir | TimelineMode::Skill))
            .map(|(i, _)| i)
    }

    /// Applies a partial/final transcript event to the rail: upserts the
    /// utterance row in place (`AC-024`) with LCP+LCS word diffing so unchanged
    /// words stay pixel-locked while new and revised tokens de-blur
    /// (`REQ-UI-10`, `AC-041`).
    fn apply_transcript(
        &mut self,
        utterance_id: UtteranceId,
        text: &GuardedText,
        confirmed_prefix: Option<&GuardedText>,
        revision: u64,
        is_partial: bool,
        at_ms: i64,
    ) {
        self.note_event_time(at_ms);
        let words = tokenize(text.as_str());
        let redacted = text.has_redactions();
        let confirmed_words = confirmed_prefix
            .map(|p| tokenize(p.as_str()).len())
            .unwrap_or(0);
        let badge = self.speaker_badge();

        if let Some((bi, ui)) = self.find_utterance(&utterance_id) {
            // Deterministic diffing (`REQ-UI-10`): skip duplicate stabilized
            // revisions; `revision == 0` engines always re-diff.
            if is_partial && revision != 0 && revision == self.timeline[bi].utterances[ui].last_revision
            {
                return;
            }
            let prev_words = std::mem::take(&mut self.timeline[bi].utterances[ui].words);
            let block = &mut self.timeline[bi];
            let row = &mut block.utterances[ui];
            let mut tokens = diff_word_spans(&prev_words, &words);
            // LocalAgreement-2 confirmed words are pixel-locked (`REQ-STT-05`).
            for tok in tokens.iter_mut().take(confirmed_words) {
                tok.class = TokenClass::Stable;
            }
            row.words = words;
            row.tokens = tokens;
            row.is_partial = is_partial;
            row.redacted = redacted;
            row.confirmed_words = confirmed_words;
            row.last_revision = revision;
            row.badge = badge;
            if at_ms > block.last_activity_ms {
                block.last_activity_ms = at_ms;
            }
            self.advance_render(at_ms);
            return;
        }

        // First sight: open (or coalesce into) the living block for this mode.
        let mode = self.utterance_mode(&utterance_id);
        let idx = match self.live_block_index(mode, at_ms) {
            Some(i) => i,
            None => self.open_block(mode, at_ms),
        };
        let mut tokens = diff_word_spans(&[], &words);
        // LocalAgreement-2 confirmed words are pixel-locked (`REQ-STT-05`).
        for tok in tokens.iter_mut().take(confirmed_words) {
            tok.class = TokenClass::Stable;
        }
        let block = &mut self.timeline[idx];
        block.utterances.push(timeline::BlockUtterance {
            utterance_id,
            badge,
            tokens,
            words,
            confirmed_words,
            is_partial,
            redacted,
            last_revision: revision,
        });
        if at_ms > block.last_activity_ms {
            block.last_activity_ms = at_ms;
        }
        self.advance_render(at_ms);
    }

    /// Removes a hallucination-filtered / quarantined utterance row; drops the
    /// block if it becomes empty (`AC-024` continuity on the rail).
    fn remove_utterance(&mut self, utterance_id: &UtteranceId) {
        if let Some((bi, ui)) = self.find_utterance(utterance_id) {
            self.timeline[bi].utterances.remove(ui);
            if !self.timeline[bi].has_content() {
                self.timeline.remove(bi);
            }
        }
    }

    fn speaker_badge(&self) -> String {
        match self.context.mode {
            ContextMode::InMeetingMuted => "YOU (Muted)".to_string(),
            ContextMode::InMeetingUnmuted => "YOU (Meeting)".to_string(),
            _ => "YOU".to_string(),
        }
    }

    pub fn recompute_menubar_state(&mut self) {
        self.menu_bar_state = if self.privacy_paused {
            MenuBarState::PausedPrivacy
        } else if self.active_prompt.is_some() {
            MenuBarState::PromptWaiting
        } else if self.context.mode == ContextMode::InMeetingMuted {
            MenuBarState::InMeetingMuted
        } else if self.context.mode == ContextMode::InMeetingUnmuted {
            MenuBarState::InMeetingUnmuted
        } else if self.is_speech_active {
            MenuBarState::ActiveSpeech
        } else {
            MenuBarState::IdleListening
        };
    }
}

/// Renders crisp 32×32 RGBA pixel bytes (`4096` bytes) matching each `MenuBarState` (`SPEC-07` §4).
pub fn render_menubar_rgba_bytes(state: MenuBarState) -> Vec<u8> {
    let size = 32usize;
    let mut rgba = vec![0u8; size * size * 4];

    let base_alpha: u8 = if state == MenuBarState::PausedPrivacy {
        110
    } else {
        235
    };

    // Draw stylized Mimir rune / soundwave vertical bars in crisp white/template foreground.
    let bar_heights = [8usize, 16, 22, 14, 19];
    let bar_xs = [6usize, 11, 16, 21, 26];
    for (&bx, &bh) in bar_xs.iter().zip(bar_heights.iter()) {
        let y_top = (size - bh) / 2;
        for y in y_top..(y_top + bh) {
            for x in bx.saturating_sub(1)..=(bx + 1).min(size - 1) {
                let idx = (y * size + x) * 4;
                rgba[idx] = 245;
                rgba[idx + 1] = 247;
                rgba[idx + 2] = 250;
                rgba[idx + 3] = base_alpha;
            }
        }
    }

    // State accent dot in top-right corner (`InMeetingMuted` = warm amber/teal attention dot;
    // `PromptWaiting` = sky blue; `MicError` = coral red).
    let badge_rgb: Option<[u8; 3]> = match state {
        MenuBarState::InMeetingMuted => Some([245, 166, 35]),
        MenuBarState::PromptWaiting => Some([56, 189, 248]),
        MenuBarState::MicError => Some([239, 68, 68]),
        MenuBarState::ActiveSpeech => Some([52, 211, 153]),
        _ => None,
    };

    if let Some([r, g, b]) = badge_rgb {
        for y in 2..10 {
            for x in 22..30 {
                let dx = x as i32 - 26;
                let dy = y as i32 - 6;
                if dx * dx + dy * dy <= 14 {
                    let idx = (y * size + x) * 4;
                    rgba[idx] = r;
                    rgba[idx + 1] = g;
                    rgba[idx + 2] = b;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }

    rgba
}

/// Renders a crisp 32×32 RGBA tray icon matching each `MenuBarState` (`SPEC-07` §4).
#[cfg(feature = "desktop-shell")]
pub fn build_menubar_rgba_icon(state: MenuBarState) -> Icon {
    let rgba = render_menubar_rgba_bytes(state);
    Icon::from_rgba(rgba, 32, 32).expect("valid 32x32 RGBA tray icon")
}

/// Headless fallback when built without the `desktop-shell` GUI feature (e.g., Linux CI / WOPR sandboxes).
#[cfg(not(feature = "desktop-shell"))]
pub fn launch_menubar_hud(
    _bus: EventBus,
    _width: u32,
    _height: u32,
    _start_pinned: bool,
    _available_mics: Vec<String>,
) {
}

/// Headless fallback when built without the `desktop-shell` GUI feature (e.g., Linux CI / WOPR sandboxes).
#[cfg(not(feature = "desktop-shell"))]
pub fn launch_menubar_hud_with_snapshot(
    _bus: EventBus,
    _width: u32,
    _height: u32,
    _start_pinned: bool,
    _available_mics: Vec<String>,
    _initial_snapshot: Option<UiSnapshot>,
) {
}

/// Places the Popover HUD cleanly in the top-right corner of the active monitor.
#[cfg(feature = "desktop-shell")]
fn position_hud_top_right(win: &dioxus::desktop::DesktopContext, full_width: u32) {
    if let Some(mon) = win
        .window
        .current_monitor()
        .or_else(|| win.window.primary_monitor())
    {
        let scale = mon.scale_factor().max(1.0);
        let mon_pos = mon.position();
        let mon_size = mon.size();
        let logical_x = (f64::from(mon_pos.x) / scale)
            + (f64::from(mon_size.width) / scale)
            - f64::from(full_width)
            - 16.0;
        let logical_y = (f64::from(mon_pos.y) / scale) + 36.0;
        win.window
            .set_outer_position(LogicalPosition::new(logical_x.max(16.0), logical_y));
    }
}

/// Brings the Popover HUD into view and activates the macOS accessory app for immediate clicks/keys.
#[cfg(feature = "desktop-shell")]
fn show_and_activate_hud(win: &dioxus::desktop::DesktopContext, full_width: u32) {
    position_hud_top_right(win, full_width);
    win.window.set_visible(true);
    mimir_platform::activate_macos_app();
    win.window.set_focus();
}

/// Immediately hides the HUD and tray icon, asks the background coordinator to drop Metal STT,
/// and guarantees process exit within 100 ms so Mimir cleanly leaves the menu bar / taskbar.
#[cfg(feature = "desktop-shell")]
fn trigger_clean_quit(
    win: &dioxus::desktop::DesktopContext,
    tray: &Option<dioxus::desktop::trayicon::TrayIcon>,
    bus: &EventBus,
) {
    win.window.set_visible(false);
    if let Some(t) = tray {
        let _ = t.set_visible(false);
    }
    bus.publish(MimirEvent::Ui(UiCommand::QuitApp));
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        std::process::exit(0);
    });
}

/// Launches the Dioxus 0.7 macOS Menu Bar + Top-Right Popover HUD (`SPEC-07`).
#[cfg(feature = "desktop-shell")]
pub fn launch_menubar_hud(
    bus: EventBus,
    width: u32,
    height: u32,
    start_pinned: bool,
    available_mics: Vec<String>,
) {
    launch_menubar_hud_with_snapshot(bus, width, height, start_pinned, available_mics, None);
}

/// Launches the Dioxus 0.7 macOS Menu Bar + Top-Right Popover HUD (`SPEC-07`),
/// pre-hydrating [`HudStateModel`] from an optional `mimird` [`UiSnapshot`]
/// before subscribing to live `EventBus` deltas (`ADR-009`, `AC-057`).
#[cfg(feature = "desktop-shell")]
pub fn launch_menubar_hud_with_snapshot(
    bus: EventBus,
    width: u32,
    height: u32,
    start_pinned: bool,
    available_mics: Vec<String>,
    initial_snapshot: Option<UiSnapshot>,
) {
    let window_builder = WindowBuilder::new()
        .with_title("Mimir")
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top(true)
        .with_visible(start_pinned)
        .with_inner_size(LogicalSize::new(f64::from(width), f64::from(height)))
        .with_position(LogicalPosition::new(1020.0, 32.0));

    let cfg = Config::new()
        .with_window(window_builder)
        .with_close_behaviour(WindowCloseBehaviour::WindowCloses);

    if start_pinned {
        bus.set_ui_visible(true);
    }

    dioxus::LaunchBuilder::desktop()
        .with_cfg(cfg)
        .with_context((
            bus,
            width,
            height,
            start_pinned,
            available_mics,
            initial_snapshot,
        ))
        .launch(MimirHudApp);
}

#[cfg(feature = "desktop-shell")]
#[component]
fn MimirHudApp() -> Element {
    let (bus, full_width, full_height, start_pinned, available_mics, initial_snapshot) =
        use_context::<(
            EventBus,
            u32,
            u32,
            bool,
            Vec<String>,
            Option<UiSnapshot>,
        )>();
    let win = use_window();

    let mut hud = use_signal(|| {
        let mut m = HudStateModel {
            visible: start_pinned,
            pinned: start_pinned,
            ..Default::default()
        };
        if let Some(first_mic) = available_mics.first() {
            m.active_mic_name = first_mic.clone();
        }
        if let Some(ref snap) = initial_snapshot {
            m.hydrate_from_snapshot(snap);
        }
        m
    });
    let mut input_draft = use_signal(String::new);
    let mut show_test_bar = use_signal(|| false);
    let mut show_tuning_drawer = use_signal(|| false);
    let mut tuning_tab = use_signal(|| "audio"); // "audio" | "context"
    let mut tuning_saved_notice = use_signal(|| false);
    let mut brain_saved_notice = use_signal(|| false);
    let mut last_shown_at = use_signal(std::time::Instant::now);

    // v1.1 (`REQ-UI-12`): pin Zone 2's scroll viewport to the live edge whenever
    // new timeline blocks/tokens arrive while `follow_live_edge` is armed.
    {
        let win_scroll = win.clone();
        use_effect(move || {
            let snap = hud.read();
            let should_scroll = snap.visible && !snap.mini_mode && snap.follow_live_edge;
            let _rev = snap.render_revision;
            let _len = snap.timeline.len();
            let _last_tail = snap.timeline.back().map(|b| {
                (
                    b.utterances.len(),
                    b.assistant_replies
                        .last()
                        .map(|r| r.streamed_text.len())
                        .unwrap_or(0),
                )
            });
            drop(snap);
            if should_scroll {
                let _ = win_scroll.webview.evaluate_script(
                    "requestAnimationFrame(() => { const el = document.getElementById('mimir-zone2-scroll'); if (el) { el.scrollTop = el.scrollHeight; } });",
                );
            }
        });
    }

    // Initialize native menu bar icon + native dropdown menu (`tray-icon` + `muda`),
    // keeping `Menu` and all `MenuItem`s alive for the entire app lifetime so macOS
    // `muda` `MenuChild` ivar pointers remain valid when items are clicked!
    let _menu_keepalive = use_hook({
        let initial_state = hud.read().menu_bar_state;
        let win_init = win.clone();
        move || {
            let build = mimir_core::current_build_info();
            let menu = Menu::new();
            let build_item = MenuItem::with_id("build_info", build.full_label(), false, None);
            let build_sep = PredefinedMenuItem::separator();
            let toggle_item = MenuItem::with_id("toggle_hud", "Show / Hide Mimir HUD", true, None);
            let pause_item = MenuItem::with_id("toggle_pause", "Pause / Resume Mic", true, None);
            let mini_item = MenuItem::with_id("toggle_mini", "Toggle Mini ADHD Reel", true, None);
            let sep_item = PredefinedMenuItem::separator();
            let quit_item = MenuItem::with_id("quit_mimir", "Quit Mimir", true, None);
            let _ = menu.append_items(&[
                &build_item,
                &build_sep,
                &toggle_item,
                &pause_item,
                &mini_item,
                &sep_item,
                &quit_item,
            ]);
            let tray = init_tray_icon(menu.clone(), Some(build_menubar_rgba_icon(initial_state)));
            // Display localized running build version & timestamp directly in the menu bar
            // and full git/build metadata in the tray hover tooltip (`SPEC-07`).
            tray.set_title(Some(build.menubar_label()));
            let _ = tray.set_tooltip(Some(build.full_label()));
            // Dioxus defaults `with_menu_on_left_click(false)`; explicitly enable it on macOS
            // so left-clicking the menu bar icon always opens Show/Hide HUD & Quit Mimir.
            tray.set_show_menu_on_left_click(true);
            if start_pinned {
                show_and_activate_hud(&win_init, full_width);
            }
            (
                menu,
                build_item,
                build_sep,
                toggle_item,
                pause_item,
                mini_item,
                sep_item,
                quit_item,
            )
        }
    });

    let tray_handle = use_tray_icon();

    // Shared menu-item dispatcher wired to both tray-menu and muda event hooks on macOS.
    let dispatch_menu_id = {
        let bus = bus.clone();
        let win = win.clone();
        let tray_for_menu = tray_handle.clone();
        move |menu_id: &str| match menu_id {
            "toggle_hud" => {
                let next_open = !hud.read().visible;
                let is_mini = hud.read().mini_mode;
                hud.write().visible = next_open;
                if next_open {
                    last_shown_at.set(std::time::Instant::now());
                    show_and_activate_hud(&win, full_width);
                } else {
                    win.window.set_visible(false);
                }
                bus.publish(MimirEvent::Ui(UiCommand::SetVisibility {
                    open: next_open,
                    mini_mode: is_mini,
                }));
            }
            "toggle_pause" => {
                let next_paused = !hud.read().privacy_paused;
                hud.write().privacy_paused = next_paused;
                bus.publish(MimirEvent::Ui(UiCommand::SetPrivacyPause {
                    paused: next_paused,
                }));
            }
            "toggle_mini" => {
                let next_mini = !hud.read().mini_mode;
                {
                    let mut w = hud.write();
                    w.mini_mode = next_mini;
                    w.visible = true;
                }
                let h = if next_mini { 145.0 } else { f64::from(full_height) };
                win.window
                    .set_inner_size(LogicalSize::new(f64::from(full_width), h));
                last_shown_at.set(std::time::Instant::now());
                show_and_activate_hud(&win, full_width);
                bus.publish(MimirEvent::Ui(UiCommand::SetVisibility {
                    open: true,
                    mini_mode: next_mini,
                }));
            }
            "quit_mimir" => {
                trigger_clean_quit(&win, &tray_for_menu, &bus);
            }
            _ => {}
        }
    };

    use_tray_menu_event_handler({
        let mut dispatch = dispatch_menu_id.clone();
        move |event| dispatch(event.id().0.as_str())
    });

    use_muda_event_handler({
        let mut dispatch = dispatch_menu_id;
        move |event| dispatch(event.id().0.as_str())
    });

    // Auto-dismiss popover when clicking outside UNLESS pinned (`AC-025`),
    // and ensure OS CloseRequested exits cleanly off the menu bar.
    use_wry_event_handler({
        let bus = bus.clone();
        let win = win.clone();
        let tray_for_close = tray_handle.clone();
        move |event, _| match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                trigger_clean_quit(&win, &tray_for_close, &bus);
            }
            Event::WindowEvent {
                event: WindowEvent::Focused(false),
                ..
            } => {
                if last_shown_at.read().elapsed() < std::time::Duration::from_millis(600) {
                    return;
                }
                let (is_visible, is_pinned, is_mini) = {
                    let r = hud.read();
                    (r.visible, r.pinned, r.mini_mode)
                };
                if is_visible && !is_pinned {
                    hud.write().visible = false;
                    win.window.set_visible(false);
                    bus.publish(MimirEvent::Ui(UiCommand::SetVisibility {
                        open: false,
                        mini_mode: is_mini,
                    }));
                }
            }
            _ => {}
        }
    });

    // Global push-to-talk shortcut (`Alt+Space` — `REQ-CTX-05`, `AC-011`).
    let _ = use_global_shortcut("alt+space", {
        let bus = bus.clone();
        move |state| {
            if state == HotKeyState::Pressed {
                bus.publish(MimirEvent::Ui(UiCommand::TriggerPushToTalk));
            }
        }
    });

    // Subscribe to `EventBus` with 50 ms coalesced UI batching (`SPEC-07` §8).
    use_future({
        let bus = bus.clone();
        let win = win.clone();
        let tray_for_loop = tray_handle.clone();
        move || {
            let bus = bus.clone();
            let win = win.clone();
            let tray_handle = tray_for_loop.clone();
            async move {
                let mut rx = bus.subscribe();
                loop {
                    let Ok(first) = rx.recv().await else {
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        continue;
                    };
                    let prev_bar = hud.read().menu_bar_state;
                    hud.write().apply_event(first);

                    // Coalesce bursty events within a 50 ms frame window (`<= 20 Hz` max UI wakeups).
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    while let Ok(ev) = rx.try_recv() {
                        hud.write().apply_event(ev);
                    }

                    let (new_bar, has_prompt, is_vis) = {
                        let r = hud.read();
                        (r.menu_bar_state, r.active_prompt.is_some(), r.visible)
                    };
                    if new_bar != prev_bar {
                        if let Some(ref tray) = tray_handle {
                            let _ = tray.set_icon(Some(build_menubar_rgba_icon(new_bar)));
                        }
                    }
                    // Surface non-focus-stealing prompt window if an `AskUser` prompt arrives (`AC-025`).
                    if has_prompt && !is_vis {
                        hud.write().visible = true;
                        win.window.set_visible(true);
                    }
                }
            }
        }
    });

    let snap = hud.read().clone();
    let build_info = mimir_core::current_build_info();
    let build_hud_text = build_info.hud_label();
    let build_full_tooltip = build_info.full_label();
    let meet_badge = match (snap.context.mode, snap.context.mute_state) {
        (ContextMode::InMeetingMuted, _) => ("Meet · MUTED", "#f59e0b"),
        (ContextMode::InMeetingUnmuted, MuteState::Unmuted) => ("Meet · LIVE", "#10b981"),
        (ContextMode::InMeetingUnmuted, _) => ("In Call", "#38bdf8"),
        (ContextMode::MeetingUpcoming, _) => ("Meeting Soon", "#a78bfa"),
        _ => ("Ambient", "#64748b"),
    };

    let bus_pin = bus.clone();
    let bus_pause = bus.clone();
    let bus_safe = bus.clone();
    let bus_mini = bus.clone();
    let win_mini = win.clone();
    let bus_hide = bus.clone();
    let win_hide = win.clone();
    let bus_quit = bus.clone();
    let win_quit = win.clone();
    let tray_quit = tray_handle.clone();
    let bus_quit_key = bus.clone();
    let win_quit_key = win.clone();
    let tray_quit_key = tray_handle.clone();
    let win_drag = win.clone();
    let bus_send = bus.clone();
    let bus_send_key = bus.clone();

    rsx! {
        div {
            tabindex: "0",
            onkeydown: move |evt| {
                let is_q = matches!(evt.key(), Key::Character(ref s) if s.eq_ignore_ascii_case("q"));
                if is_q && evt.modifiers().meta() {
                    trigger_clean_quit(&win_quit_key, &tray_quit_key, &bus_quit_key);
                }
            },
            style: "font-family: -apple-system, BlinkMacSystemFont, 'SF Pro Text', sans-serif; \
                    background: rgba(15, 23, 42, 0.95); color: #f1f5f9; border: 1px solid rgba(148, 163, 184, 0.22); \
                    border-radius: 14px; display: flex; flex-direction: column; height: 100vh; width: 100vw; \
                    overflow: hidden; box-sizing: border-box; user-select: text; outline: none;",

            // ── ZONE 1: Pinned Top Status & Audio Strip (`SPEC-07` §5) ──
            div {
                style: "padding: 10px 12px; border-bottom: 1px solid rgba(148, 163, 184, 0.16); \
                        background: rgba(30, 41, 59, 0.75); flex-shrink: 0;",
                div {
                    style: "display: flex; align-items: center; justify-content: space-between; gap: 6px;",
                    div {
                        title: "Drag to move Mimir HUD",
                        onmousedown: move |_| {
                            let _ = win_drag.window.drag_window();
                        },
                        style: "display: flex; align-items: center; gap: 6px; font-weight: 600; font-size: 13px; cursor: grab; user-select: none;",
                        span { style: "color: {meet_badge.1};", "●" }
                        span { "Mimir" }
                        span {
                            style: "font-size: 11px; padding: 2px 7px; border-radius: 999px; \
                                    background: rgba(255,255,255,0.08); color: {meet_badge.1};",
                            "{meet_badge.0}"
                        }
                        if snap.context.granola_active {
                            span {
                                style: "font-size: 10px; padding: 2px 6px; border-radius: 999px; \
                                        background: rgba(16, 185, 129, 0.16); color: #34d399;",
                                "Granola ✓"
                            }
                        }
                    }
                    div {
                        style: "display: flex; gap: 4px; align-items: center;",
                        button {
                            title: "Live Audio, VAD & Context Window Tuning",
                            style: if *show_tuning_drawer.read() {
                                "background: rgba(56, 189, 248, 0.28); color: #7dd3fc; border: none; border-radius: 6px; padding: 3px 6px; font-size: 11px; cursor: pointer;"
                            } else {
                                "background: rgba(255,255,255,0.08); color: #e2e8f0; border: none; border-radius: 6px; padding: 3px 6px; font-size: 11px; cursor: pointer;"
                            },
                            onclick: move |_| {
                                let cur = *show_tuning_drawer.read();
                                show_tuning_drawer.set(!cur);
                                tuning_saved_notice.set(false);
                                brain_saved_notice.set(false);
                            },
                            "⚙"
                        }
                        button {
                            title: "Toggle Test Bench",
                            style: if *show_test_bar.read() {
                                "background: rgba(167, 139, 250, 0.25); color: #c4b5fd; border: none; border-radius: 6px; padding: 3px 6px; font-size: 11px; cursor: pointer;"
                            } else {
                                "background: rgba(255,255,255,0.08); color: #e2e8f0; border: none; border-radius: 6px; padding: 3px 6px; font-size: 11px; cursor: pointer;"
                            },
                            onclick: move |_| {
                                let cur = *show_test_bar.read();
                                show_test_bar.set(!cur);
                            },
                            "🧪"
                        }
                        button {
                            title: "Toggle Screen-Share Safe Mode",
                            style: "background: rgba(255,255,255,0.08); color: #e2e8f0; border: none; \
                                    border-radius: 6px; padding: 3px 7px; font-size: 11px; cursor: pointer;",
                            onclick: move |_| {
                                let next = !hud.read().screen_share_safe;
                                hud.write().screen_share_safe = next;
                                bus_safe.publish(MimirEvent::Ui(UiCommand::SetScreenShareSafe { enabled: next }));
                            },
                            if snap.screen_share_safe { "🙈 Safe" } else { "👁" }
                        }
                        button {
                            title: "Toggle Mini ADHD Reel Mode",
                            style: "background: rgba(255,255,255,0.08); color: #e2e8f0; border: none; \
                                    border-radius: 6px; padding: 3px 7px; font-size: 11px; cursor: pointer;",
                            onclick: move |_| {
                                let next = !hud.read().mini_mode;
                                hud.write().mini_mode = next;
                                let h = if next { 162.0 } else { f64::from(full_height) };
                                win_mini.window.set_inner_size(LogicalSize::new(f64::from(full_width), h));
                                bus_mini.publish(MimirEvent::Ui(UiCommand::SetVisibility { open: true, mini_mode: next }));
                            },
                            if snap.mini_mode { "▾" } else { "▴" }
                        }
                        button {
                            title: "Pin HUD open",
                            style: if snap.pinned {
                                "background: rgba(56, 189, 248, 0.25); color: #38bdf8; border: none; border-radius: 6px; padding: 3px 7px; font-size: 11px; cursor: pointer;"
                            } else {
                                "background: rgba(255,255,255,0.08); color: #cbd5e1; border: none; border-radius: 6px; padding: 3px 7px; font-size: 11px; cursor: pointer;"
                            },
                            onclick: move |_| {
                                let next = !hud.read().pinned;
                                hud.write().pinned = next;
                                bus_pin.publish(MimirEvent::Ui(UiCommand::SetPinned { pinned: next }));
                            },
                            "📌"
                        }
                        button {
                            title: "Pause / Resume Microphone",
                            style: if snap.privacy_paused {
                                "background: rgba(239, 68, 68, 0.25); color: #fca5a5; border: none; border-radius: 6px; padding: 3px 7px; font-size: 11px; cursor: pointer;"
                            } else {
                                "background: rgba(255,255,255,0.08); color: #cbd5e1; border: none; border-radius: 6px; padding: 3px 7px; font-size: 11px; cursor: pointer;"
                            },
                            onclick: move |_| {
                                let next = !hud.read().privacy_paused;
                                hud.write().privacy_paused = next;
                                bus_pause.publish(MimirEvent::Ui(UiCommand::SetPrivacyPause { paused: next }));
                            },
                            if snap.privacy_paused { "▶" } else { "⏸" }
                        }
                        button {
                            title: "Hide HUD to Menu Bar",
                            style: "background: rgba(255,255,255,0.08); color: #cbd5e1; border: none; \
                                    border-radius: 6px; padding: 3px 7px; font-size: 11px; font-weight: 700; cursor: pointer;",
                            onclick: move |_| {
                                let is_mini = hud.read().mini_mode;
                                hud.write().visible = false;
                                win_hide.window.set_visible(false);
                                bus_hide.publish(MimirEvent::Ui(UiCommand::SetVisibility {
                                    open: false,
                                    mini_mode: is_mini,
                                }));
                            },
                            "−"
                        }
                        button {
                            title: "Quit Mimir completely (⌘Q)",
                            style: "background: rgba(239, 68, 68, 0.25); color: #fecaca; border: 1px solid rgba(239, 68, 68, 0.45); \
                                    border-radius: 6px; padding: 2px 7px; font-size: 11px; font-weight: 700; cursor: pointer;",
                            onclick: move |_| {
                                trigger_clean_quit(&win_quit, &tray_quit, &bus_quit);
                            },
                            "✕ Quit"
                        }
                    }
                }

                // Localized running build timestamp & incremental version strip (`SPEC-07`)
                div {
                    title: "{build_full_tooltip}",
                    style: "display: flex; align-items: center; justify-content: space-between; margin-top: 4px; \
                            font-size: 10px; color: #94a3b8; font-family: ui-monospace, SFMono-Regular, Menlo, monospace; \
                            font-variant-numeric: tabular-nums; user-select: text;",
                    span {
                        style: "padding: 1px 6px; border-radius: 999px; background: rgba(15, 23, 42, 0.55); \
                                border: 1px solid rgba(148, 163, 184, 0.2); color: #cbd5e1;",
                        "{build_hud_text}"
                    }
                    span {
                        style: "color: #64748b;",
                        "rev {build_info.git_sha}"
                    }
                }

                // Event-batched lightweight SVG audio bar visualizer + live mic selector
                div {
                    style: "display: flex; align-items: center; justify-content: space-between; margin-top: 6px; font-size: 11px; color: #94a3b8; gap: 8px;",
                    if available_mics.len() > 1 {
                        {
                            let bus_mic = bus.clone();
                            rsx! {
                                select {
                                    style: "background: rgba(15,23,42,0.85); color: #cbd5e1; border: 1px solid rgba(148,163,184,0.25); \
                                            border-radius: 5px; padding: 2px 5px; font-size: 11px; max-width: 240px;",
                                    onchange: move |e| {
                                        let chosen = e.value();
                                        hud.write().active_mic_name = chosen.clone();
                                        bus_mic.publish(MimirEvent::Ui(UiCommand::SelectMicrophone { device_uid: chosen }));
                                    },
                                    for mic in available_mics.iter() {
                                        option {
                                            key: "{mic}",
                                            value: "{mic}",
                                            selected: *mic == snap.active_mic_name,
                                            "🎙 {mic}"
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        span { "🎙 {snap.active_mic_name}" }
                    }
                    div {
                        style: "display: flex; align-items: flex-end; gap: 2px; height: 14px;",
                        for (idx, level) in snap.rms_bars.iter().enumerate() {
                            {
                                let h_px = (level * 14.0).max(2.0) as u32;
                                let bar_col = if snap.privacy_paused { "#475569" } else if snap.is_speech_active { "#34d399" } else { "#64748b" };
                                rsx! {
                                    span {
                                        key: "{idx}",
                                        style: "display: inline-block; width: 3px; height: {h_px}px; background: {bar_col}; border-radius: 2px;",
                                    }
                                }
                            }
                        }
                    }
                }

                // Live Runtime Tuning Drawer (`⚙`, `SPEC-04`, `SPEC-07`): Audio/VAD & Sliding Context Window
                if *show_tuning_drawer.read() {
                    {
                        let active_tab = *tuning_tab.read();
                        let t = snap.audio_tuning.clone();
                        let b = snap.brain_tuning.clone();
                        let floor_db = t.vad_floor_dbfs();
                        let mic_above_floor = snap.last_rms_db >= floor_db;
                        let mic_col = if mic_above_floor { "#34d399" } else { "#94a3b8" };
                        let vad_col = if snap.last_vad_prob >= t.speech_start_threshold {
                            "#34d399"
                        } else if snap.last_vad_prob >= t.speech_end_threshold {
                            "#fbbf24"
                        } else {
                            "#94a3b8"
                        };
                        let start_ms = t.speech_start_frames * 32;
                        let partial_label = if t.partial_stride_ms == 0 {
                            "Off".to_string()
                        } else {
                            format!("{} ms", t.partial_stride_ms)
                        };
                        let publish_tuning = {
                            let bus_pub = bus.clone();
                            move |next: RuntimeAudioTuning, persist: bool| {
                                let clean = next.sanitized();
                                hud.write().audio_tuning = clean.clone();
                                tuning_saved_notice.set(persist);
                                bus_pub.publish(MimirEvent::Ui(UiCommand::UpdateAudioTuning {
                                    tuning: clean,
                                    persist,
                                }));
                            }
                        };
                        let publish_brain = {
                            let bus_pub = bus.clone();
                            move |next: RuntimeBrainTuning, persist: bool| {
                                let clean = next.sanitized();
                                hud.write().brain_tuning = clean.clone();
                                brain_saved_notice.set(persist);
                                bus_pub.publish(MimirEvent::Ui(UiCommand::UpdateBrainTuning {
                                    tuning: clean,
                                    persist,
                                }));
                            }
                        };
                        let bus_clear_ctx = bus.clone();
                        let mut p_bal = publish_tuning.clone();
                        let mut p_soft = publish_tuning.clone();
                        let mut p_long = publish_tuning.clone();
                        let mut p_noisy = publish_tuning.clone();
                        let mut p_floor = publish_tuning.clone();
                        let mut p_snr = publish_tuning.clone();
                        let mut p_start = publish_tuning.clone();
                        let mut p_end = publish_tuning.clone();
                        let mut p_frames = publish_tuning.clone();
                        let mut p_hang = publish_tuning.clone();
                        let mut p_agc = publish_tuning.clone();
                        let mut p_part = publish_tuning.clone();
                        let mut p_save = publish_tuning.clone();
                        let mut p_reset = publish_tuning.clone();
                        let t_floor = t.clone();
                        let t_snr = t.clone();
                        let t_start = t.clone();
                        let t_end = t.clone();
                        let t_frames = t.clone();
                        let t_hang = t.clone();
                        let t_agc = t.clone();
                        let t_part = t.clone();
                        let t_save = t.clone();

                        let mut pb_bal = publish_brain.clone();
                        let mut pb_laser = publish_brain.clone();
                        let mut pb_rapid = publish_brain.clone();
                        let mut pb_deep = publish_brain.clone();
                        let mut pb_utts = publish_brain.clone();
                        let mut pb_age = publish_brain.clone();
                        let mut pb_tok = publish_brain.clone();
                        let mut pb_eps = publish_brain.clone();
                        let mut pb_quiet = publish_brain.clone();
                        let mut pb_words = publish_brain.clone();
                        let mut pb_stale = publish_brain.clone();
                        let mut pb_coal = publish_brain.clone();
                        let mut pb_reel = publish_brain.clone();
                        let mut pb_pref = publish_brain.clone();
                        let mut pb_dwell = publish_brain.clone();
                        let mut pb_conf = publish_brain.clone();
                        let mut pb_drift = publish_brain.clone();
                        let mut pb_save = publish_brain.clone();
                        let mut pb_reset = publish_brain.clone();
                        let b_utts = b.clone();
                        let b_age = b.clone();
                        let b_tok = b.clone();
                        let b_eps = b.clone();
                        let b_quiet = b.clone();
                        let b_words = b.clone();
                        let b_stale = b.clone();
                        let b_coal = b.clone();
                        let b_reel = b.clone();
                        let b_pref = b.clone();
                        let b_dwell = b.clone();
                        let b_conf = b.clone();
                        let b_drift = b.clone();
                        let b_save = b.clone();
                        let theme_badge = match snap.conversation_state.theme_stability {
                            ThemeStability::Idle => ("Idle", "#64748b"),
                            ThemeStability::Forming => ("Forming", "#38bdf8"),
                            ThemeStability::Anchored => ("Anchored", "#34d399"),
                            ThemeStability::Shifting => ("Shifting…", "#fbbf24"),
                        };
                        rsx! {
                            div {
                                style: "margin-top: 8px; padding: 8px; border-radius: 8px; \
                                        background: rgba(15, 23, 42, 0.78); border: 1px solid rgba(56, 189, 248, 0.28); \
                                        font-size: 10.5px; color: #cbd5e1; max-height: 320px; overflow-y: auto;",
                                // Drawer tab bar: Audio & VAD | Context Window
                                div {
                                    style: "display: flex; gap: 4px; margin-bottom: 7px; padding-bottom: 6px; border-bottom: 1px solid rgba(148,163,184,0.16);",
                                    button {
                                        style: if active_tab == "audio" {
                                            "flex: 1; background: rgba(56, 189, 248, 0.25); color: #e0f2fe; border: 1px solid rgba(56,189,248,0.45); border-radius: 6px; padding: 4px 6px; font-size: 10.5px; font-weight: 600; cursor: pointer;"
                                        } else {
                                            "flex: 1; background: rgba(148, 163, 184, 0.12); color: #94a3b8; border: 1px solid transparent; border-radius: 6px; padding: 4px 6px; font-size: 10.5px; cursor: pointer;"
                                        },
                                        onclick: move |_| tuning_tab.set("audio"),
                                        "🎙 Audio & VAD"
                                    }
                                    button {
                                        style: if active_tab == "context" {
                                            "flex: 1; background: rgba(167, 139, 250, 0.28); color: #ede9fe; border: 1px solid rgba(167,139,250,0.48); border-radius: 6px; padding: 4px 6px; font-size: 10.5px; font-weight: 600; cursor: pointer;"
                                        } else {
                                            "flex: 1; background: rgba(148, 163, 184, 0.12); color: #94a3b8; border: 1px solid transparent; border-radius: 6px; padding: 4px 6px; font-size: 10.5px; cursor: pointer;"
                                        },
                                        onclick: move |_| tuning_tab.set("context"),
                                        "🧠 Context Window"
                                    }
                                }
                                if active_tab == "audio" {
                                    // Live acoustic meter readout so user can dial directly against their mic floor
                                    div {
                                        style: "display: flex; justify-content: space-between; align-items: center; \
                                                padding: 4px 6px; margin-bottom: 6px; border-radius: 6px; \
                                                background: rgba(30, 41, 59, 0.9); font-family: ui-monospace, SFMono-Regular, Menlo, monospace; \
                                                font-variant-numeric: tabular-nums; font-size: 10px;",
                                        span { style: "color: {mic_col};", "Mic {snap.last_rms_db:.1} dBFS" }
                                        span { style: "color: {vad_col};", "VAD {snap.last_vad_prob:.2}" }
                                        span {
                                            style: if snap.is_speech_active { "color: #34d399; font-weight: 700;" } else { "color: #64748b;" },
                                            if snap.is_speech_active { "● SPEAKING" } else { "○ IDLE" }
                                        }
                                    }
                                    // 1-click tuning presets
                                    div {
                                        style: "display: flex; flex-wrap: wrap; gap: 4px; margin-bottom: 7px;",
                                        button {
                                            style: "background: rgba(148,163,184,0.18); color: #e2e8f0; border: none; border-radius: 5px; padding: 3px 6px; font-size: 10px; cursor: pointer;",
                                            onclick: move |_| p_bal(RuntimeAudioTuning::default(), false),
                                            "Balanced"
                                        }
                                        button {
                                            style: "background: rgba(16,185,129,0.22); color: #6ee7b7; border: none; border-radius: 5px; padding: 3px 6px; font-size: 10px; cursor: pointer;",
                                            onclick: move |_| p_soft(RuntimeAudioTuning::preset_soft_desk(), false),
                                            "Soft / Desk Mic"
                                        }
                                        button {
                                            style: "background: rgba(56,189,248,0.22); color: #7dd3fc; border: none; border-radius: 5px; padding: 3px 6px; font-size: 10px; cursor: pointer;",
                                            onclick: move |_| p_long(RuntimeAudioTuning::preset_long_thoughts(), false),
                                            "No-Chop / Long Pauses"
                                        }
                                        button {
                                            style: "background: rgba(245,158,11,0.22); color: #fcd34d; border: none; border-radius: 5px; padding: 3px 6px; font-size: 10px; cursor: pointer;",
                                            onclick: move |_| p_noisy(RuntimeAudioTuning::preset_noisy_room(), false),
                                            "Noisy Room"
                                        }
                                    }
                                    // Slider grid
                                    div {
                                        style: "display: flex; flex-direction: column; gap: 6px;",
                                        // 1. Noise Gate Floor (dBFS -> linear RMS)
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Hard amplitude floor gate below which frames are treated as room noise.", "Noise Gate (Floor)" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{floor_db:.1} dBFS ({t.vad_floor_rms:.3})" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "-54",
                                                max: "-28",
                                                step: "1",
                                                value: "{floor_db.round() as i32}",
                                                style: "width: 100%; accent-color: #38bdf8;",
                                                oninput: move |e| {
                                                    if let Ok(db) = e.value().parse::<f32>() {
                                                        let mut next = t_floor.clone();
                                                        next.vad_floor_rms = 10f32.powf(db / 20.0);
                                                        p_floor(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 2. SNR Margin
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Minimum signal-to-noise ratio above adaptive room noise floor.", "SNR Margin (Voice vs Floor)" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{t.vad_snr_min:.1}×" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "1.2",
                                                max: "5.5",
                                                step: "0.1",
                                                value: "{t.vad_snr_min:.1}",
                                                style: "width: 100%; accent-color: #38bdf8;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<f32>() {
                                                        let mut next = t_snr.clone();
                                                        next.vad_snr_min = v;
                                                        p_snr(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 3. Onset Hysteresis (High threshold)
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "VAD probability required to START an utterance (upper hysteresis threshold).", "Onset Start (Hysteresis Hi)" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{t.speech_start_threshold:.2}" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "0.15",
                                                max: "0.85",
                                                step: "0.05",
                                                value: "{t.speech_start_threshold:.2}",
                                                style: "width: 100%; accent-color: #38bdf8;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<f32>() {
                                                        let mut next = t_start.clone();
                                                        next.speech_start_threshold = v;
                                                        p_start(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 4. Keep-Alive Hysteresis (Low threshold)
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Lower VAD probability that keeps an active utterance alive across softer syllables.", "Keep-Alive (Hysteresis Lo)" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{t.speech_end_threshold:.2}" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "0.05",
                                                max: "0.70",
                                                step: "0.05",
                                                value: "{t.speech_end_threshold:.2}",
                                                style: "width: 100%; accent-color: #38bdf8;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<f32>() {
                                                        let mut next = t_end.clone();
                                                        next.speech_end_threshold = v;
                                                        p_end(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 5. Onset Debounce Frames
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Consecutive 32 ms voiced frames required before opening an utterance.", "Onset Debounce" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{t.speech_start_frames} frames ({start_ms} ms)" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "2",
                                                max: "10",
                                                step: "1",
                                                value: "{t.speech_start_frames}",
                                                style: "width: 100%; accent-color: #38bdf8;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<u32>() {
                                                        let mut next = t_frames.clone();
                                                        next.speech_start_frames = v;
                                                        p_frames(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 6. Endpointing Hangover Timeout
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "How long silence must last before endpointing (finalizing) the utterance. Raise to stop mid-sentence chopping.", "Hangover Timeout (Endpointing)" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{t.hangover_silence_ms} ms" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "300",
                                                max: "2500",
                                                step: "50",
                                                value: "{t.hangover_silence_ms}",
                                                style: "width: 100%; accent-color: #38bdf8;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<u32>() {
                                                        let mut next = t_hang.clone();
                                                        next.hangover_silence_ms = v;
                                                        p_hang(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 7. Soft-Speech AGC Max Boost
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Maximum software gain multiplier applied to quiet speech before Whisper.", "Soft-Speech AGC Max" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{t.agc_max_gain:.1}×" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "1.0",
                                                max: "8.0",
                                                step: "0.5",
                                                value: "{t.agc_max_gain:.1}",
                                                style: "width: 100%; accent-color: #38bdf8;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<f32>() {
                                                        let mut next = t_agc.clone();
                                                        next.agc_max_gain = v;
                                                        p_agc(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 8. Streaming Partial Stride
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Interval between live preview decodes while speaking (0 = Off).", "Live Partial Stride" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{partial_label}" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "0",
                                                max: "3000",
                                                step: "200",
                                                value: "{t.partial_stride_ms}",
                                                style: "width: 100%; accent-color: #38bdf8;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<u32>() {
                                                        let mut next = t_part.clone();
                                                        next.partial_stride_ms = if v > 0 && v < 400 { 400 } else { v };
                                                        p_part(next, false);
                                                    }
                                                },
                                            }
                                        }
                                    }
                                    // Save / Reset actions
                                    div {
                                        style: "display: flex; justify-content: space-between; align-items: center; margin-top: 8px; padding-top: 6px; border-top: 1px solid rgba(148,163,184,0.16);",
                                        button {
                                            style: "background: rgba(16,185,129,0.25); color: #6ee7b7; border: 1px solid rgba(16,185,129,0.4); border-radius: 5px; padding: 3px 8px; font-size: 10.5px; font-weight: 600; cursor: pointer;",
                                            onclick: move |_| p_save(t_save.clone(), true),
                                            if *tuning_saved_notice.read() { "Saved to config.toml ✓" } else { "💾 Save to config.toml" }
                                        }
                                        button {
                                            style: "background: rgba(148,163,184,0.16); color: #cbd5e1; border: none; border-radius: 5px; padding: 3px 8px; font-size: 10.5px; cursor: pointer;",
                                            onclick: move |_| p_reset(RuntimeAudioTuning::default(), false),
                                            "↺ Reset Defaults"
                                        }
                                    }
                                } else {
                                    // ── Sliding Context Window & Dual-Horizon Theme Tuning Tab ──
                                    div {
                                        style: "padding: 5px 7px; margin-bottom: 6px; border-radius: 6px; \
                                                background: rgba(30, 41, 59, 0.9); border: 1px solid rgba(167, 139, 250, 0.25); \
                                                font-size: 10px; line-height: 1.35;",
                                        div {
                                            style: "display: flex; justify-content: space-between; align-items: center; gap: 6px;",
                                            span {
                                                style: "color: #ddd6fe; font-weight: 600;",
                                                "🏛 {snap.conversation_state.long_term_theme}"
                                            }
                                            span {
                                                style: "padding: 1px 5px; border-radius: 999px; background: rgba(15,23,42,0.75); \
                                                        color: {theme_badge.1}; font-family: ui-monospace, monospace; font-size: 9.5px;",
                                                "{theme_badge.0}"
                                            }
                                        }
                                        div {
                                            style: "color: #94a3b8; margin-top: 2px;",
                                            "🧭 {snap.conversation_state.short_term_topic}"
                                        }
                                        if !snap.conversation_state.active_provider.is_empty() || snap.conversation_state.theme_similarity_pct.is_some() {
                                            div {
                                                style: "display: flex; justify-content: space-between; margin-top: 3px; font-size: 9.5px; color: #64748b; font-family: ui-monospace, monospace;",
                                                span {
                                                    if snap.conversation_state.active_provider.is_empty() {
                                                        "model: pending"
                                                    } else {
                                                        "model: {snap.conversation_state.active_provider}"
                                                    }
                                                }
                                                if let Some(sim) = snap.conversation_state.theme_similarity_pct {
                                                    span { "theme_sim: {sim}%" }
                                                }
                                            }
                                        }
                                    }
                                    div {
                                        style: "display: flex; flex-wrap: wrap; gap: 4px; margin-bottom: 7px;",
                                        button {
                                            style: "background: rgba(148,163,184,0.18); color: #e2e8f0; border: none; border-radius: 5px; padding: 3px 6px; font-size: 10px; cursor: pointer;",
                                            onclick: move |_| pb_bal(RuntimeBrainTuning::default(), false),
                                            "Balanced"
                                        }
                                        button {
                                            style: "background: rgba(167,139,250,0.25); color: #ddd6fe; border: none; border-radius: 5px; padding: 3px 6px; font-size: 10px; cursor: pointer;",
                                            onclick: move |_| pb_laser(RuntimeBrainTuning::preset_laser_focus(), false),
                                            "Laser Focus (Short)"
                                        }
                                        button {
                                            style: "background: rgba(56,189,248,0.22); color: #7dd3fc; border: none; border-radius: 5px; padding: 3px 6px; font-size: 10px; cursor: pointer;",
                                            onclick: move |_| pb_rapid(RuntimeBrainTuning::preset_rapid_live(), false),
                                            "Rapid / Live"
                                        }
                                        button {
                                            style: "background: rgba(16,185,129,0.22); color: #6ee7b7; border: none; border-radius: 5px; padding: 3px 6px; font-size: 10px; cursor: pointer;",
                                            onclick: move |_| pb_deep(RuntimeBrainTuning::preset_deep_meeting(), false),
                                            "Deep Meeting (Wide)"
                                        }
                                    }
                                    div {
                                        style: "display: flex; flex-direction: column; gap: 6px;",
                                        // 1. Hot Window Utterances
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "How many recent utterances stay verbatim in the sliding context window for interpretations.", "Hot Window Utterances" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{b.hot_window_max_utterances} utts" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "1",
                                                max: "60",
                                                step: "1",
                                                value: "{b.hot_window_max_utterances}",
                                                style: "width: 100%; accent-color: #a78bfa;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<usize>() {
                                                        let mut next = b_utts.clone();
                                                        next.hot_window_max_utterances = v;
                                                        pb_utts(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 2. Hot Window Time Span
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Seconds of prior conversation kept hot before aging out into compacted cold episodes.", "Hot Window Time Span" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{b.hot_window_max_age_secs} s" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "15",
                                                max: "600",
                                                step: "15",
                                                value: "{b.hot_window_max_age_secs}",
                                                style: "width: 100%; accent-color: #a78bfa;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<u64>() {
                                                        let mut next = b_age.clone();
                                                        next.hot_window_max_age_secs = v;
                                                        pb_age(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 3. Prompt Token Budget
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Maximum context tokens sent to the interpretation model (always retains the most recent words).", "Prompt Token Budget" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{b.max_context_tokens} tok" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "500",
                                                max: "8000",
                                                step: "250",
                                                value: "{b.max_context_tokens}",
                                                style: "width: 100%; accent-color: #a78bfa;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<usize>() {
                                                        let mut next = b_tok.clone();
                                                        next.max_context_tokens = v;
                                                        pb_tok(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 4. Compacted Older Episode Carry-Over
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Number of older compacted topic summaries re-injected into new prompts (0 = no carry-over from older topics).", "Older Episode Carry-Over" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{b.recent_episode_summaries_max} episodes" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "0",
                                                max: "8",
                                                step: "1",
                                                value: "{b.recent_episode_summaries_max}",
                                                style: "width: 100%; accent-color: #a78bfa;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<usize>() {
                                                        let mut next = b_eps.clone();
                                                        next.recent_episode_summaries_max = v;
                                                        pb_eps(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 5. Batch Quiet Pause
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Quiet pause after speaking before triggering an ambient interpretation refresh.", "Interpretation Quiet Pause" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{b.batch_quiet_window_ms as f32 / 1000.0:.1} s" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "1000",
                                                max: "12000",
                                                step: "500",
                                                value: "{b.batch_quiet_window_ms}",
                                                style: "width: 100%; accent-color: #a78bfa;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<u64>() {
                                                        let mut next = b_quiet.clone();
                                                        next.batch_quiet_window_ms = v;
                                                        pb_quiet(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 6. Batch Word Threshold
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Number of spoken words that force an interpretation pass even without a pause.", "Words Before Refresh" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{b.batch_word_threshold} words" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "10",
                                                max: "150",
                                                step: "5",
                                                value: "{b.batch_word_threshold}",
                                                style: "width: 100%; accent-color: #a78bfa;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<usize>() {
                                                        let mut next = b_words.clone();
                                                        next.batch_word_threshold = v;
                                                        pb_words(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 7. Max Batch Staleness
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Maximum seconds buffered before forcing an interpretation refresh during steady speech.", "Max Batch Staleness" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{b.batch_max_staleness_ms / 1000} s" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "4000",
                                                max: "45000",
                                                step: "1000",
                                                value: "{b.batch_max_staleness_ms}",
                                                style: "width: 100%; accent-color: #a78bfa;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<u64>() {
                                                        let mut next = b_stale.clone();
                                                        next.batch_max_staleness_ms = v;
                                                        pb_stale(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 8. Block Merge / Coalesce Window
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Gap before consecutive utterances open a new timeline interpretation block instead of merging.", "Block Merge Gap" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{b.block_coalesce_window_ms as f32 / 1000.0:.1} s" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "1500",
                                                max: "15000",
                                                step: "500",
                                                value: "{b.block_coalesce_window_ms}",
                                                style: "width: 100%; accent-color: #a78bfa;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<i64>() {
                                                        let mut next = b_coal.clone();
                                                        next.block_coalesce_window_ms = v;
                                                        pb_coal(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 9. ADHD Context Reel Anti-Flicker Interval
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Minimum interval before the pinned bottom ADHD Context Reel can switch topics.", "ADHD Reel Hysteresis" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{b.adhd_reel_min_update_interval_ms as f32 / 1000.0:.1} s" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "1500",
                                                max: "30000",
                                                step: "500",
                                                value: "{b.adhd_reel_min_update_interval_ms}",
                                                style: "width: 100%; accent-color: #a78bfa;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<i64>() {
                                                        let mut next = b_reel.clone();
                                                        next.adhd_reel_min_update_interval_ms = v;
                                                        pb_reel(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 10. Connector Prefetch Cooldown
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Cooldown before re-searching Obsidian/Drive/Gmail for the same recurring topic entity.", "Search Re-Query Cooldown" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{b.prefetch_cooldown_secs} s" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "15",
                                                max: "600",
                                                step: "15",
                                                value: "{b.prefetch_cooldown_secs}",
                                                style: "width: 100%; accent-color: #a78bfa;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<u64>() {
                                                        let mut next = b_pref.clone();
                                                        next.prefetch_cooldown_secs = v;
                                                        pb_pref(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 11. Long-Term Theme Dwell Time
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Minimum seconds an anchored long-term theme holds before shifting to a new overarching theme.", "Long-Term Theme Dwell" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{b.long_term_theme_min_dwell_secs} s" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "15",
                                                max: "300",
                                                step: "15",
                                                value: "{b.long_term_theme_min_dwell_secs}",
                                                style: "width: 100%; accent-color: #a78bfa;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<u64>() {
                                                        let mut next = b_dwell.clone();
                                                        next.long_term_theme_min_dwell_secs = v;
                                                        pb_dwell(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 12. Long-Term Theme Shift Confirmations
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Consecutive divergent interpretation batches required before promoting a new overarching theme.", "Theme Shift Confirmations" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{b.long_term_theme_confirmations} passes" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "1",
                                                max: "5",
                                                step: "1",
                                                value: "{b.long_term_theme_confirmations}",
                                                style: "width: 100%; accent-color: #a78bfa;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<u32>() {
                                                        let mut next = b_conf.clone();
                                                        next.long_term_theme_confirmations = v;
                                                        pb_conf(next, false);
                                                    }
                                                },
                                            }
                                        }
                                        // 13. System-1 Embedding Drift Threshold
                                        div {
                                            div {
                                                style: "display: flex; justify-content: space-between;",
                                                span { title: "Cosine similarity floor below which local embeddings flag semantic drift away from the anchored theme.", "Semantic Drift Threshold" }
                                                span { style: "font-family: ui-monospace, monospace; color: #f8fafc;", "{b.embedding_drift_threshold_pct}%" }
                                            }
                                            input {
                                                r#type: "range",
                                                min: "25",
                                                max: "80",
                                                step: "2",
                                                value: "{b.embedding_drift_threshold_pct}",
                                                style: "width: 100%; accent-color: #a78bfa;",
                                                oninput: move |e| {
                                                    if let Ok(v) = e.value().parse::<u32>() {
                                                        let mut next = b_drift.clone();
                                                        next.embedding_drift_threshold_pct = v;
                                                        pb_drift(next, false);
                                                    }
                                                },
                                            }
                                        }
                                    }
                                    // Save / Clear Window / Reset actions
                                    div {
                                        style: "display: flex; justify-content: space-between; align-items: center; gap: 4px; margin-top: 8px; padding-top: 6px; border-top: 1px solid rgba(148,163,184,0.16);",
                                        button {
                                            style: "background: rgba(16,185,129,0.25); color: #6ee7b7; border: 1px solid rgba(16,185,129,0.4); border-radius: 5px; padding: 3px 7px; font-size: 10px; font-weight: 600; cursor: pointer;",
                                            onclick: move |_| pb_save(b_save.clone(), true),
                                            if *brain_saved_notice.read() { "Saved ✓" } else { "💾 Save" }
                                        }
                                        button {
                                            title: "Clear active sliding window, warm entities, and older episode carry-over right now",
                                            style: "background: rgba(245,158,11,0.22); color: #fcd34d; border: 1px solid rgba(245,158,11,0.38); border-radius: 5px; padding: 3px 7px; font-size: 10px; cursor: pointer;",
                                            onclick: move |_| {
                                                bus_clear_ctx.publish(MimirEvent::Ui(UiCommand::ClearContextWindow));
                                            },
                                            "🧹 Clear Window"
                                        }
                                        button {
                                            style: "background: rgba(148,163,184,0.16); color: #cbd5e1; border: none; border-radius: 5px; padding: 3px 7px; font-size: 10px; cursor: pointer;",
                                            onclick: move |_| pb_reset(RuntimeBrainTuning::default(), false),
                                            "↺ Reset"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // Optional collapsible interactive Test Bench (`🧪`) for instant live scenario verification
                if *show_test_bar.read() {
                    {
                        let bus_t1 = bus.clone();
                        let bus_t2 = bus.clone();
                        let bus_t3 = bus.clone();
                        let bus_t4 = bus.clone();
                        let bus_t5 = bus.clone();
                        rsx! {
                            div {
                                style: "margin-top: 8px; padding-top: 7px; border-top: 1px dashed rgba(148,163,184,0.2); \
                                        display: flex; flex-wrap: wrap; gap: 4px; font-size: 10.5px;",
                                button {
                                    style: "background: rgba(245,158,11,0.2); color: #fcd34d; border: none; border-radius: 5px; padding: 3px 6px; cursor: pointer;",
                                    onclick: move |_| {
                                        bus_t1.publish(MimirEvent::Ui(UiCommand::SimulateMeetState { in_call: true, muted: Some(true) }));
                                    },
                                    "Sim: Meet Muted"
                                }
                                button {
                                    style: "background: rgba(16,185,129,0.2); color: #6ee7b7; border: none; border-radius: 5px; padding: 3px 6px; cursor: pointer;",
                                    onclick: move |_| {
                                        bus_t2.publish(MimirEvent::Ui(UiCommand::SimulateMeetState { in_call: true, muted: Some(false) }));
                                    },
                                    "Sim: Meet Live"
                                }
                                button {
                                    style: "background: rgba(148,163,184,0.16); color: #cbd5e1; border: none; border-radius: 5px; padding: 3px 6px; cursor: pointer;",
                                    onclick: move |_| {
                                        bus_t3.publish(MimirEvent::Ui(UiCommand::SimulateMeetState { in_call: false, muted: None }));
                                    },
                                    "Sim: End Call"
                                }
                                button {
                                    style: "background: rgba(239,68,68,0.2); color: #fca5a5; border: none; border-radius: 5px; padding: 3px 6px; cursor: pointer;",
                                    onclick: move |_| {
                                        bus_t4.publish(MimirEvent::Ui(UiCommand::SimulateSpokenUtterance {
                                            raw_speech: "Hold on, my PIN is four eight two nine".to_string(),
                                        }));
                                    },
                                    "Sim: PIN Guard"
                                }
                                button {
                                    style: "background: rgba(56,189,248,0.2); color: #7dd3fc; border: none; border-radius: 5px; padding: 3px 6px; cursor: pointer;",
                                    onclick: move |_| {
                                        bus_t5.publish(MimirEvent::Ui(UiCommand::SimulateSpokenUtterance {
                                            raw_speech: "Mimir, show me Rust Dioxus desktop tray icon".to_string(),
                                        }));
                                    },
                                    "Sim: Show-Me Search"
                                }
                            }
                        }
                    }
                }
            }

            // ── ZONE 2: Option D Timeline Rail — chronological statement blocks with
            //    Tinted Inset running summaries (`SPEC-07` §5.1, `REQ-UI-09`–`REQ-UI-12`) ──
            if !snap.mini_mode {
                div {
                    id: "mimir-zone2-scroll",
                    style: "flex: 1; overflow-y: auto; padding: 8px 10px 2px 8px; display: flex; flex-direction: column; gap: 7px; font-size: 12.5px;",
                    onwheel: move |evt| {
                        // v1.1 (`REQ-UI-12`): scrolling up releases smart auto-scroll.
                        if evt.delta().strip_units().y < 0.0 {
                            hud.write().note_user_scrolled_up();
                        }
                    },

                    // Soft De-Blur stylesheet (`REQ-UI-10`) — keyframes plus the
                    // automatic `prefers-reduced-motion` opacity-only fallback.
                    div {
                        style: "display: none;",
                        dangerous_inner_html: format!("<style>{SOFT_DEBLUR_CSS}</style>"),
                    },

                    for notice in snap.shield_notices.iter() {
                        div {
                            style: "padding: 6px 8px; border-radius: 8px; background: rgba(245, 158, 11, 0.14); color: #fcd34d; font-size: 11px;",
                            "🛡 {notice}"
                        }
                    }

                    // One row per coalesced timeline block: 40px gutter + 2px rail + content.
                    for (b_idx, block) in snap.timeline.iter().enumerate() {
                        div {
                            key: "{block.block_id}",
                            style: "display: flex; gap: 8px;",
                            div {
                                style: "width: {TIMELINE_GUTTER_WIDTH_PX}px; flex-shrink: 0; font-family: 'SF Mono', Menlo, monospace; \
                                        font-size: 10px; color: #64748b; text-align: right; padding-top: 3px;",
                                "{format_gutter_timestamp(block.started_at_ms)}"
                            }
                            div {
                                class: if block.mode == TimelineMode::MutedAside
                                    && b_idx + 1 == snap.timeline.len()
                                {
                                    "m-rail-live".to_string()
                                } else {
                                    String::new()
                                },
                                style: "width: {TIMELINE_RAIL_WIDTH_PX}px; flex-shrink: 0; border-radius: 1px; \
                                        background: {block.mode.rail_color()}; align-self: stretch;",
                            }
                            div {
                                class: if block.summary.as_ref().map(|s| s.is_settled()).unwrap_or(false) {
                                    "m-settled".to_string()
                                } else {
                                    String::new()
                                },
                                style: "flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 4px;",

                                // Tinted Inset running summary directly above the transcription (`REQ-UI-10`).
                                if let Some(summary) = block.summary.clone() {
                                    div {
                                        style: "padding: 5px 8px; border-radius: 7px; \
                                                border: 1px solid {block.mode.tint_border()}; \
                                                background: {block.mode.tint_fill()}; font-size: 11.5px; color: #e2e8f0;",
                                        span {
                                            style: "font-weight: 700; color: {block.mode.rail_color()}; font-size: 10px; margin-right: 5px;",
                                            "{summary.badge()}"
                                        }
                                        "{summary.text}"
                                    }
                                }

                                // Live transcription rows — word-level Soft De-Blur token spans.
                                for row in block.utterances.iter() {
                                    div {
                                        key: "{row.utterance_id}",
                                        style: if row.is_partial {
                                            "color: #f8fafc; line-height: 1.4; opacity: 0.82;"
                                        } else {
                                            "color: #f8fafc; line-height: 1.4;"
                                        },
                                        div {
                                            style: "font-size: 10px; font-weight: 600; color: #94a3b8; margin-bottom: 1px;",
                                            "{row.badge}"
                                            if row.is_partial { " · live…" }
                                        }
                                        div {
                                            for (t_idx, tok) in row.tokens.iter().enumerate() {
                                                span {
                                                    key: "{t_idx}",
                                                    class: if tok.redacted {
                                                        "m-tok m-redact".to_string()
                                                    } else {
                                                        match tok.class {
                                                            TokenClass::Stable => "m-tok m-stable".to_string(),
                                                            TokenClass::Entering => "m-tok m-enter".to_string(),
                                                            TokenClass::Revised => "m-tok m-rev".to_string(),
                                                        }
                                                    },
                                                    "{tok.word} "
                                                }
                                            }
                                        }
                                    }
                                }

                                // `✦ Mimir noticed` interpretation notes anchored in-place.
                                for note in block.interpretation_notes.iter() {
                                    div {
                                        style: "font-size: 11px; color: #a78bfa;",
                                        "✦ Mimir noticed: {note}"
                                    }
                                }

                                // Context chips anchored to the utterances that surfaced them.
                                for chip in block.context_chips.iter() {
                                    {
                                        let target_clone = chip.open_target.clone();
                                        let bus_open = bus.clone();
                                        let snip = if snap.screen_share_safe {
                                            "Preview hidden (Screen-Share Safe Mode)".to_string()
                                        } else {
                                            chip.snippet.as_str().to_string()
                                        };
                                        rsx! {
                                            div {
                                                key: "{chip.id}",
                                                style: "padding: 5px 8px; border-radius: 7px; background: rgba(30, 41, 59, 0.9); \
                                                        border: 1px solid rgba(56, 189, 248, 0.22); cursor: pointer; font-size: 11.5px;",
                                                onclick: move |_| {
                                                    bus_open.publish(MimirEvent::Ui(UiCommand::OpenContextTarget(target_clone.clone())));
                                                },
                                                span { style: "font-weight: 600; color: #7dd3fc;", "📎 {chip.title} ↗" }
                                                div { style: "color: #94a3b8; font-size: 10.5px; margin-top: 2px;", "{snip}" }
                                            }
                                        }
                                    }
                                }

                                // Skill ribbons anchored in-place (`REQ-UI-11`).
                                for (skill_id, skill_summary) in block.skill_ribbons.iter() {
                                    div {
                                        key: "{skill_id}",
                                        style: "padding: 5px 8px; border-radius: 7px; background: rgba(16, 185, 129, 0.14); \
                                                border: 1px solid rgba(16, 185, 129, 0.28); font-size: 11.5px;",
                                        span { style: "font-weight: 600; color: #34d399;", "⚡ {skill_id}" }
                                        span { style: "color: #e2e8f0;", " — {skill_summary}" }
                                    }
                                }

                                // `[REDACTED:*]` guard pills anchored in-place (`REQ-UI-11`).
                                for pill in block.redaction_pills.iter() {
                                    span {
                                        key: "{pill}",
                                        class: "m-tok m-redact".to_string(),
                                        style: "margin-right: 4px; align-self: flex-start;",
                                        "{pill}"
                                    }
                                }

                                // Streamed assistant replies anchored in their originating block (`AC-043`).
                                for reply in block.assistant_replies.iter() {
                                    div {
                                        key: "{reply.interaction_id}",
                                        style: "padding: 6px 9px; border-radius: 8px; background: rgba(56, 189, 248, 0.12); \
                                                border-left: 2px solid #38bdf8; color: #f1f5f9; white-space: pre-wrap; font-size: 12px;",
                                        div {
                                            style: "font-size: 10px; font-weight: 700; color: #38bdf8; margin-bottom: 2px;",
                                            if reply.complete { "🤖 MIMIR" } else { "🤖 MIMIR · streaming…" }
                                        }
                                        "{reply.streamed_text}"
                                    }
                                }
                            }
                        }
                    }

                    // Live-edge anchor target for the smart auto-scroll jump cue (`REQ-UI-12`).
                    div { id: "mimir-live-edge", style: "height: 1px; flex-shrink: 0;" }
                }

                // `↓ Jump to live` cue once the user scrolls away from the live edge (`REQ-UI-12`).
                if !snap.follow_live_edge && !snap.timeline.is_empty() {
                    button {
                        onclick: {
                            let win_jump = win.clone();
                            move |_| {
                                hud.write().jump_to_live();
                                let _ = win_jump.webview.evaluate_script(
                                    "requestAnimationFrame(() => { const el = document.getElementById('mimir-zone2-scroll'); if (el) { el.scrollTop = el.scrollHeight; } });",
                                );
                            }
                        },
                        style: "margin: 2px 10px 4px 58px; align-self: flex-start; background: rgba(56, 189, 248, 0.18); \
                                color: #7dd3fc; border: 1px solid rgba(56, 189, 248, 0.35); border-radius: 999px; \
                                padding: 3px 10px; font-size: 11px; text-decoration: none; cursor: pointer; flex-shrink: 0;",
                        "↓ Jump to live"
                    }
                }

                // Inline interactive `AskUser` prompt box (`SPEC-06`, `SPEC-07` §7)
                if let Some(prompt) = snap.active_prompt.clone() {
                    div {
                        style: "margin: 0 10px 8px 10px; padding: 10px; border-radius: 10px; \
                                background: rgba(30, 58, 138, 0.85); border: 1px solid #60a5fa; flex-shrink: 0;",
                        div { style: "font-size: 12px; font-weight: 700; color: #bfdbfe;", "🤖 {prompt.title}" }
                        div { style: "font-size: 11.5px; color: #e2e8f0; margin: 4px 0 8px 0;", "{prompt.body}" }
                        div {
                            style: "display: flex; flex-wrap: wrap; gap: 6px;",
                            for opt in prompt.options.iter() {
                                {
                                    let pid = prompt.prompt_id.clone();
                                    let oid = opt.id.clone();
                                    let bus_opt = bus.clone();
                                    rsx! {
                                        button {
                                            key: "{oid}",
                                            style: "background: #38bdf8; color: #0f172a; font-weight: 600; border: none; \
                                                    border-radius: 6px; padding: 4px 10px; font-size: 11.5px; cursor: pointer;",
                                            onclick: move |_| {
                                                hud.write().active_prompt = None;
                                                bus_opt.publish(MimirEvent::Ui(UiCommand::ResolveUserPrompt {
                                                    prompt_id: pid.clone(),
                                                    selected_option_id: Some(oid.clone()),
                                                    free_text: None,
                                                }));
                                            },
                                            "{opt.label}"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // Quiet text input fallback — Enter-to-send (`REQ-UI-11`)
                div {
                    style: "padding: 6px 10px; border-top: 1px solid rgba(148,163,184,0.14); display: flex; gap: 6px; flex-shrink: 0;",
                    input {
                        style: "flex: 1; background: rgba(15,23,42,0.8); color: #f8fafc; border: 1px solid rgba(148,163,184,0.28); \
                                border-radius: 7px; padding: 5px 8px; font-size: 12px; outline: none;",
                        placeholder: "Ask Mimir or type 'Mimir, show me...'",
                        value: "{input_draft}",
                        oninput: move |e| input_draft.set(e.value()),
                        onkeydown: move |evt| {
                            if evt.key() == Key::Enter {
                                let text = input_draft.read().trim().to_string();
                                if !text.is_empty() {
                                    input_draft.set(String::new());
                                    bus_send_key.publish(MimirEvent::Ui(UiCommand::SubmitTextPrompt { raw_text: text }));
                                }
                            }
                        },
                    }
                    button {
                        style: "background: #0284c7; color: white; border: none; border-radius: 7px; padding: 5px 10px; font-size: 12px; cursor: pointer;",
                        onclick: move |_| {
                            let text = input_draft.read().trim().to_string();
                            if !text.is_empty() {
                                input_draft.set(String::new());
                                bus_send.publish(MimirEvent::Ui(UiCommand::SubmitTextPrompt { raw_text: text }));
                            }
                        },
                        "Send"
                    }
                }
            }

            // ── ZONE 3: Pinned Bottom Dual-Horizon Context Panel & ADHD Context Reel (`SPEC-04`, `SPEC-07` §6, `AC-024`) ──
            {
                let cs = &snap.conversation_state;
                let short_now = if cs.revision > 0 && !cs.short_term_topic.is_empty() {
                    cs.short_term_topic.as_str()
                } else {
                    snap.adhd_reel.right_now.as_str()
                };
                let (stab_label, stab_col) = match cs.theme_stability {
                    ThemeStability::Idle => ("Idle", "#64748b"),
                    ThemeStability::Forming => ("Forming", "#38bdf8"),
                    ThemeStability::Anchored => ("Anchored", "#34d399"),
                    ThemeStability::Shifting => ("Shifting…", "#fbbf24"),
                };
                rsx! {
                    div {
                        style: "padding: 9px 12px; background: linear-gradient(180deg, rgba(30,41,59,0.96), rgba(15,23,42,0.99)); \
                                border-top: 2px solid rgba(56, 189, 248, 0.42); flex-shrink: 0; font-size: 11.5px; line-height: 1.35;",
                        if cs.theme_stability != ThemeStability::Idle {
                            div {
                                style: "display: flex; justify-content: space-between; align-items: center; gap: 6px; \
                                        margin-bottom: 4px; padding-bottom: 4px; border-bottom: 1px solid rgba(148,163,184,0.14);",
                                span {
                                    style: "font-weight: 700; color: #ddd6fe; font-size: 11px;",
                                    "🏛 THEME · {cs.long_term_theme}"
                                }
                                span {
                                    style: "font-size: 9.5px; padding: 1px 6px; border-radius: 999px; \
                                            background: rgba(15,23,42,0.72); color: {stab_col}; \
                                            font-family: ui-monospace, monospace; white-space: nowrap;",
                                    "{stab_label}"
                                }
                            }
                            if !cs.long_term_anchors.is_empty() {
                                div {
                                    style: "display: flex; flex-wrap: wrap; gap: 4px; margin-bottom: 4px;",
                                    for anchor in cs.long_term_anchors.iter().take(4) {
                                        span {
                                            key: "{anchor}",
                                            style: "font-size: 9.5px; padding: 1px 6px; border-radius: 999px; \
                                                    background: rgba(167,139,250,0.16); color: #c4b5fd; \
                                                    border: 1px solid rgba(167,139,250,0.28);",
                                            "{anchor}"
                                        }
                                    }
                                }
                            }
                        }
                        div {
                            style: "display: flex; justify-content: space-between; align-items: center; gap: 6px; font-weight: 700; color: #f8fafc;",
                            span { "🧭 NOW · {short_now}" }
                            if !cs.conversation_intent.is_empty() {
                                span {
                                    style: "font-size: 9.5px; padding: 1px 5px; border-radius: 999px; \
                                            background: rgba(56,189,248,0.16); color: #7dd3fc; \
                                            font-weight: 500; white-space: nowrap;",
                                    "{cs.conversation_intent}"
                                }
                            }
                        }
                        if !cs.key_insight.is_empty() {
                            div {
                                style: "color: #cbd5e1; margin-top: 2px; font-size: 11px;",
                                "✦ {cs.key_insight}"
                            }
                        }
                        div {
                            style: "color: #94a3b8; margin-top: 3px; cursor: pointer;",
                            onclick: move |_| {
                                let cur = hud.read().show_breadcrumbs;
                                hud.write().show_breadcrumbs = !cur;
                            },
                            "↩ FROM · {snap.adhd_reel.where_we_came_from}"
                        }
                        if snap.show_breadcrumbs && (!snap.breadcrumb_history.is_empty() || !cs.prior_themes.is_empty()) {
                            div {
                                style: "margin-top: 4px; padding: 4px 8px; background: rgba(15,23,42,0.8); border-radius: 6px; color: #cbd5e1; font-size: 10.5px;",
                                if !cs.prior_themes.is_empty() {
                                    div {
                                        style: "color: #c4b5fd; font-weight: 600; margin-bottom: 2px;",
                                        "Prior Themes:"
                                    }
                                    for (idx, pt) in cs.prior_themes.iter().enumerate() {
                                        div { key: "pt-{idx}", "🏛 {pt}" }
                                    }
                                }
                                for (idx, bc) in snap.breadcrumb_history.iter().enumerate() {
                                    div { key: "{idx}", "• {bc}" }
                                }
                            }
                        }
                        if !snap.adhd_reel.active_threads.is_empty() {
                            div {
                                style: "color: #38bdf8; margin-top: 3px; font-size: 11px;",
                                "◦ OPEN · {snap.adhd_reel.active_threads.join(\" · \")}"
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mimir_core::{
        AddressingDecision, BlockRefinementState, ContextItem, ContextSource, DiscardReason,
        GuardedText, OpenTarget,
    };

    fn gt(s: &str) -> GuardedText {
        GuardedText::__new_from_speech_guard(s.to_string(), Vec::new())
    }

    fn partial(
        uid: &UtteranceId,
        text: &str,
        confirmed: &str,
        revision: u64,
        at_ms: i64,
    ) -> MimirEvent {
        MimirEvent::Transcript(TranscriptEvent::Partial {
            utterance_id: uid.clone(),
            text: gt(text),
            confirmed_prefix: gt(confirmed),
            volatile_tail: GuardedText::default(),
            revision,
            emitted_at_ms: at_ms,
        })
    }

    fn final_evt(uid: &UtteranceId, text: &str, at_ms: i64) -> MimirEvent {
        MimirEvent::Transcript(TranscriptEvent::Final {
            utterance_id: uid.clone(),
            text: gt(text),
            quarantined_secret: false,
            language: "en".to_string(),
            words: Vec::new(),
            started_at_ms: at_ms - 500,
            ended_at_ms: at_ms,
            audio_path: None,
            engine_id: "parakeet-coreml".to_string(),
            inference_ms: 15,
        })
    }

    fn block_refined(
        block_id: &str,
        anchors: &[UtteranceId],
        summary: &str,
        state: BlockRefinementState,
        revision: u64,
    ) -> MimirEvent {
        MimirEvent::Brain(BrainEvent::BlockRefined {
            block_id: block_id.to_string(),
            utterance_ids: anchors.to_vec(),
            running_summary: gt(summary),
            state,
            revision,
        })
    }

    #[test]
    fn replaces_streaming_partials_in_place_and_suppresses_hidden_telemetry_ac024_ac026() {
        let mut hud = HudStateModel::default();
        assert!(!hud.visible);

        // AC-026: Telemetry ignored when hidden!
        let before = hud.rms_bars;
        hud.apply_event(MimirEvent::Audio(AudioEvent::Telemetry {
            rms_db: -6.0,
            vad_probability: 0.95,
            is_speech: true,
        }));
        assert_eq!(hud.rms_bars, before);

        // Open HUD -> partial then final shares `UtteranceId` with zero duplicate rows (`AC-024`)!
        hud.apply_event(MimirEvent::Ui(UiCommand::SetVisibility {
            open: true,
            mini_mode: false,
        }));
        let uid = UtteranceId::new();
        hud.apply_event(partial(&uid, "Mimir show", "", 1, 100));
        hud.apply_event(partial(&uid, "Mimir, show me Dioxus docs.", "Mimir, show me", 2, 160));
        assert_eq!(hud.timeline.len(), 1);
        assert_eq!(hud.timeline[0].utterances.len(), 1);
        assert!(hud.timeline[0].utterances[0].is_partial);

        hud.apply_event(final_evt(&uid, "Mimir, show me Dioxus docs.", 500));
        assert_eq!(hud.timeline.len(), 1);
        assert_eq!(hud.timeline[0].utterances.len(), 1);
        assert!(!hud.timeline[0].utterances[0].is_partial);
        let row = &hud.timeline[0].utterances[0];
        let joined = row
            .tokens
            .iter()
            .map(|t| t.word.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(joined, "Mimir, show me Dioxus docs.");

        // Verify all 8 menu bar icon states generate valid 32x32 RGBA buffers (`AC-023`).
        for state in [
            MenuBarState::IdleListening,
            MenuBarState::ActiveSpeech,
            MenuBarState::InMeetingUnmuted,
            MenuBarState::InMeetingMuted,
            MenuBarState::ThinkingOrAction,
            MenuBarState::PromptWaiting,
            MenuBarState::PausedPrivacy,
            MenuBarState::MicError,
        ] {
            let bytes = render_menubar_rgba_bytes(state);
            assert_eq!(bytes.len(), 32 * 32 * 4);
            #[cfg(feature = "desktop-shell")]
            {
                let _icon = build_menubar_rgba_icon(state);
            }
        }
    }

    /// AC-040 (`REQ-UI-09`): Zone 2 renders one chronological timeline —
    /// consecutive same-mode utterances within `< 4.0 s` coalesce into one
    /// block; pauses and mode shifts advance the rail downward with
    /// mode-colored `2 px` rails beside a `40 px` monospace timestamp gutter.
    #[test]
    fn timeline_rail_coalesces_blocks_and_semantic_modes_ac040() {
        let mut hud = HudStateModel::default();
        hud.apply_event(MimirEvent::Ui(UiCommand::SetVisibility {
            open: true,
            mini_mode: false,
        }));

        // Ambient solo speech: two statements within the 4.0 s window coalesce.
        let u1 = UtteranceId::new();
        let u2 = UtteranceId::new();
        hud.apply_event(final_evt(&u1, "Aligning the Panther Lake QBR with Q3 enablement", 600_000));
        hud.apply_event(final_evt(&u2, "so the rack arrives in time", 602_500));
        assert_eq!(hud.timeline.len(), 1, "same mode + <4.0s gap coalesces");
        assert_eq!(hud.timeline[0].utterances.len(), 2);
        assert_eq!(hud.timeline[0].mode, TimelineMode::Ambient);

        // A >= 4.0 s pause settles the entry and advances the rail downward.
        let u3 = UtteranceId::new();
        hud.apply_event(final_evt(&u3, "New statement after a pause", 620_000));
        assert_eq!(hud.timeline.len(), 2);
        assert!(hud.timeline[0].started_at_ms <= hud.timeline[1].started_at_ms);
        assert_ne!(hud.timeline[0].block_id, hud.timeline[1].block_id);

        // Mode shifts always split: in-meeting speech gets the emerald rail.
        hud.apply_event(MimirEvent::ContextChanged(SituationalContext {
            mode: ContextMode::InMeetingUnmuted,
            updated_at_ms: 621_000,
            ..SituationalContext::default()
        }));
        let u4 = UtteranceId::new();
        hud.apply_event(final_evt(&u4, "Welcome everyone", 621_500));
        assert_eq!(hud.timeline.len(), 3);
        assert_eq!(hud.timeline[2].mode, TimelineMode::InMeeting);
        assert_eq!(hud.timeline[2].mode.rail_color(), "#10b981");

        // Muted aside gets the amber rail.
        hud.apply_event(MimirEvent::ContextChanged(SituationalContext {
            mode: ContextMode::InMeetingMuted,
            updated_at_ms: 622_000,
            ..SituationalContext::default()
        }));
        let u5 = UtteranceId::new();
        hud.apply_event(final_evt(&u5, "private note to self", 622_500));
        assert_eq!(hud.timeline.len(), 4);
        assert_eq!(hud.timeline[3].mode, TimelineMode::MutedAside);
        assert_eq!(hud.timeline[3].mode.rail_color(), "#f59e0b");

        // 40 px monospace gutter + 2 px rail geometry (`REQ-UI-09`).
        assert_eq!(TIMELINE_GUTTER_WIDTH_PX, 40);
        assert_eq!(TIMELINE_RAIL_WIDTH_PX, 2);
        assert_eq!(format_gutter_timestamp(hud.timeline[0].started_at_ms), "00:10");
    }

    /// AC-041 (`REQ-UI-10`): word-level LCP+LCS diffing — unchanged words stay
    /// pixel-locked (`Stable`), newly spoken words de-blur in (`Entering`), and
    /// revised spans animate as targeted revisions (`Revised`).
    #[test]
    fn soft_deblur_word_diff_locks_unchanged_tokens_ac041() {
        let mut hud = HudStateModel::default();
        hud.apply_event(MimirEvent::Ui(UiCommand::SetVisibility {
            open: true,
            mini_mode: false,
        }));
        let uid = UtteranceId::new();

        // Fresh words de-blur in; the LocalAgreement-2 confirmed prefix locks.
        hud.apply_event(partial(&uid, "push it to", "push", 1, 1_000));
        let row = &hud.timeline[0].utterances[0];
        assert_eq!(row.tokens[0].class, TokenClass::Stable);
        assert_eq!(row.tokens[1].class, TokenClass::Entering);
        assert_eq!(row.tokens[2].class, TokenClass::Entering);

        // Pure append: prefix locked, tail enters softly.
        hud.apply_event(partial(&uid, "push it to Desember fifth", "push it to", 2, 1_060));
        let row = &hud.timeline[0].utterances[0];
        assert_eq!(row.tokens[3].class, TokenClass::Entering);
        assert_eq!(row.tokens[4].class, TokenClass::Entering);

        // Phonetic mid-utterance revision: only the corrected word animates.
        hud.apply_event(partial(&uid, "push it to December fifth please", "push it to", 3, 1_200));
        let row = &hud.timeline[0].utterances[0];
        let classes: Vec<TokenClass> = row.tokens.iter().map(|t| t.class).collect();
        assert_eq!(
            classes,
            vec![
                TokenClass::Stable,
                TokenClass::Stable,
                TokenClass::Stable,
                TokenClass::Revised,
                TokenClass::Stable,
                TokenClass::Entering,
            ],
            "unchanged words stay pixel-locked; only the revision de-blurs"
        );

        // Redacted tokens always render as pills (`REQ-UI-11`).
        let u2 = UtteranceId::new();
        hud.apply_event(partial(&u2, "my PIN is [REDACTED:PIN]", "", 1, 2_000));
        let row = &hud.timeline[0].utterances[1];
        assert!(!row.tokens[2].redacted);
        assert!(row.tokens[3].redacted);
    }

    /// AC-042 (`REQ-UI-10`): render updates coalesce to `<= 20 Hz`, and a
    /// hidden HUD drives exactly `0` frames (`AC-026`).
    #[test]
    fn render_frames_coalesce_to_20hz_and_hidden_is_zero_ac042_ac026() {
        // Hidden HUD: zero render frames regardless of event storms.
        let mut hud = HudStateModel::default();
        let uid = UtteranceId::new();
        for i in 0..10 {
            hud.apply_event(partial(&uid, "storm of partials", "", i + 1, 1_000 + i as i64 * 4));
        }
        assert_eq!(hud.render_frames(), 0, "hidden HUD drives 0 frames");
        assert_eq!(hud.render_revision, 0);

        // Visible HUD: 10 rapid partials inside one 50 ms window coalesce to 1 frame.
        hud.apply_event(MimirEvent::Ui(UiCommand::SetVisibility {
            open: true,
            mini_mode: false,
        }));
        for i in 0..10 {
            hud.apply_event(partial(&uid, "storm of partials again", "", 100 + i, 2_000 + i as i64 * 4));
        }
        assert_eq!(hud.render_frames(), 1, "bursty partials batch into one frame");
        assert_eq!(hud.render_revision, 1);

        // Sustained 2 ms event storms stay capped at <= 20 Hz.
        for i in 0..500 {
            hud.apply_event(partial(&uid, "sustained stream", "", 1_000 + i, 3_000 + i as i64 * 2));
        }
        assert!(
            hud.render_frames() <= 22 && hud.render_frames() >= 20,
            "frames: {}",
            hud.render_frames()
        );
    }

    /// AC-044 (UI side, `REQ-BRN-08`): the Tinted Inset tracks the progressive
    /// block summary through `Forming` -> `Refining` -> `Settled` with badge
    /// transitions and settled recession.
    #[test]
    fn tinted_inset_running_summary_forming_refining_settled_ac044() {
        let mut hud = HudStateModel::default();
        hud.apply_event(MimirEvent::Ui(UiCommand::SetVisibility {
            open: true,
            mini_mode: false,
        }));
        let u1 = UtteranceId::new();
        let u2 = UtteranceId::new();
        hud.apply_event(final_evt(&u1, "Let's keep the dry run on Tuesday afternoon", 10_000));
        hud.apply_event(final_evt(&u2, "actually no, push it to October fifth", 12_000));

        // Forming: first-pass digest on block open, anchored by utterance ids.
        hud.apply_event(block_refined(
            "blk-000001",
            std::slice::from_ref(&u1),
            "Dry run Tuesday afternoon",
            BlockRefinementState::Forming,
            1,
        ));
        assert_eq!(hud.timeline.len(), 1);
        assert_eq!(hud.timeline[0].block_id, "blk-000001", "brain block id adopted");
        let summary = hud.timeline[0].summary.as_ref().unwrap();
        assert_eq!(summary.text, "Dry run Tuesday afternoon");
        assert_eq!(summary.badge(), "✦ Refining…");
        assert!(!summary.is_settled());

        // Refining: mid-thought self-correction rewrites the inset in place.
        hud.apply_event(block_refined(
            "blk-000001",
            &[u1.clone(), u2.clone()],
            "Revised: push it to October fifth",
            BlockRefinementState::Refining,
            2,
        ));
        let summary = hud.timeline[0].summary.as_ref().unwrap();
        assert_eq!(summary.text, "Revised: push it to October fifth");
        assert_eq!(summary.badge(), "✦ Updated");
        assert_eq!(summary.revision, 2);

        // Settled: the statement locks and the block recedes.
        hud.apply_event(block_refined(
            "blk-000001",
            &[u2],
            "Push the dry run to October 5th",
            BlockRefinementState::Settled,
            3,
        ));
        let summary = hud.timeline[0].summary.as_ref().unwrap();
        assert_eq!(summary.badge(), "✦ Summary");
        assert!(summary.is_settled());

        // A later statement gets its own inset; chronology preserved.
        let u3 = UtteranceId::new();
        hud.apply_event(final_evt(&u3, "totally different topic", 30_000));
        hud.apply_event(block_refined(
            "blk-000002",
            &[u3],
            "Different topic",
            BlockRefinementState::Forming,
            1,
        ));
        assert_eq!(hud.timeline.len(), 2);
        assert_ne!(
            hud.timeline[0].summary.as_ref().unwrap().badge(),
            hud.timeline[1].summary.as_ref().unwrap().badge()
        );
    }

    /// AC-043 (`REQ-UI-11`): context chips, skill ribbons, redaction pills,
    /// and streamed assistant replies anchor chronologically inside their
    /// originating timeline block.
    #[test]
    fn anchors_chips_ribbons_pills_and_streams_chronologically_ac043() {
        let mut hud = HudStateModel::default();
        hud.apply_event(MimirEvent::Ui(UiCommand::SetVisibility {
            open: true,
            mini_mode: false,
        }));
        let u1 = UtteranceId::new();
        hud.apply_event(final_evt(&u1, "Mimir, pull up the Panther Lake QBR notes", 10_000));

        // Addressing reclassifies the rail segment to sky (To Mimir).
        hud.apply_event(MimirEvent::Addressing(AddressingDecision {
            utterance_id: u1.clone(),
            classification: AddressingClass::DirectToMimir,
            score: 0.97,
            matched_skill_id: None,
            reasons: Vec::new(),
        }));
        assert_eq!(hud.timeline[0].mode, TimelineMode::ToMimir);

        // Context chips anchor inside the originating block.
        let item = ContextItem {
            id: "ctx-1".to_string(),
            source: ContextSource::Obsidian,
            title: "Panther Lake QBR".to_string(),
            snippet: gt("Q3 enablement notes"),
            updated_at_ms: Some(9_000),
            relevance_score: 0.92,
            open_target: OpenTarget::None,
            metadata: serde_json::json!({}),
        };
        hud.apply_event(MimirEvent::Brain(BrainEvent::ContextItemsSurfaced {
            topic: "Panther Lake".to_string(),
            utterance_ids: vec![u1.clone()],
            items: vec![item],
        }));
        assert_eq!(hud.timeline[0].context_chips.len(), 1);
        assert_eq!(hud.timeline[0].context_chips[0].title, "Panther Lake QBR");

        // Skill ribbons anchor too; the flat pill list stays (harness surface).
        hud.apply_event(MimirEvent::Skill(SkillEvent::SkillCompleted {
            skill_id: "show-me".to_string(),
            summary: "Surfaced 3 Obsidian hits".to_string(),
            action_outcome: None,
        }));
        assert_eq!(hud.timeline[0].skill_ribbons.len(), 1);
        assert!(hud.skill_pills.iter().any(|p| p.skill_id == "show-me"));

        // Guard pills anchor to the block that uttered the secret.
        hud.apply_event(MimirEvent::Guard(GuardEvent::SecretRedacted {
            utterance_id: Some(u1.clone()),
            kinds: vec![RedactionKind::PinOrOtp],
            cooldown_armed_ms: None,
        }));
        assert_eq!(hud.timeline[0].redaction_pills.len(), 1);
        assert_eq!(hud.timeline[0].redaction_pills[0], "[REDACTED:PIN]");
        assert_eq!(hud.shield_notices.len(), 1);

        // Streamed reply accumulates in-place then completes (`AC-043`).
        let iid = InteractionId::new();
        hud.apply_event(MimirEvent::Brain(BrainEvent::AssistantStreamDelta {
            interaction_id: iid.clone(),
            delta_text: "Panther ".to_string(),
        }));
        hud.apply_event(MimirEvent::Brain(BrainEvent::AssistantStreamDelta {
            interaction_id: iid.clone(),
            delta_text: "Lake Q3 alignment".to_string(),
        }));
        let reply = &hud.timeline[0].assistant_replies[0];
        assert_eq!(reply.streamed_text, "Panther Lake Q3 alignment");
        assert!(!reply.complete);
        hud.apply_event(MimirEvent::Brain(BrainEvent::AssistantResponseComplete {
            interaction_id: iid,
            markdown: "Panther Lake Q3 alignment.".to_string(),
            citations: Vec::new(),
            proposed_actions: Vec::new(),
        }));
        let reply = &hud.timeline[0].assistant_replies[0];
        assert!(reply.complete);
        assert_eq!(reply.streamed_text, "Panther Lake Q3 alignment.");
    }

    /// `REQ-UI-12`: smart auto-scroll releases when the user scrolls up and
    /// re-pins via "Jump to live".
    #[test]
    fn smart_auto_scroll_releases_and_jump_to_live_req_ui12() {
        let mut hud = HudStateModel::default();
        assert!(hud.follow_live_edge, "HUD starts pinned to the live edge");
        hud.apply_event(MimirEvent::Ui(UiCommand::SetVisibility {
            open: true,
            mini_mode: false,
        }));
        let uid = UtteranceId::new();
        hud.apply_event(final_evt(&uid, "some live speech", 10_000));

        hud.note_user_scrolled_up();
        assert!(!hud.follow_live_edge, "scrolling up releases the live edge");
        hud.jump_to_live();
        assert!(hud.follow_live_edge, "Jump to live re-pins the live edge");
    }

    /// Hallucination-filtered partials vanish from the rail without leaving
    /// empty blocks behind (`AC-024` continuity).
    #[test]
    fn discarded_partial_removes_row_and_empty_block() {
        let mut hud = HudStateModel::default();
        hud.apply_event(MimirEvent::Ui(UiCommand::SetVisibility {
            open: true,
            mini_mode: false,
        }));
        let uid = UtteranceId::new();
        hud.apply_event(partial(&uid, "hallucinated words", "", 1, 1_000));
        assert_eq!(hud.timeline.len(), 1);
        hud.apply_event(MimirEvent::Transcript(TranscriptEvent::Discarded {
            utterance_id: uid,
            reason: DiscardReason::HallucinationFiltered,
        }));
        assert!(hud.timeline.is_empty(), "empty block removed from the rail");
    }

    /// `AC-057`: re-attaching an ephemeral client hydrates `HudStateModel`
    /// directly from `mimird`'s `UiSnapshot` (mic, context, privacy pause,
    /// existing transcript timeline, notes, and assistant replies).
    #[test]
    fn hydrates_timeline_mic_and_context_from_daemon_snapshot_ac057() {
        let mut hud = HudStateModel {
            visible: true,
            ..Default::default()
        };
        let uid = UtteranceId::new();
        let snap = UiSnapshot {
            revision: 7,
            updated_at_ms: 500_000,
            active_mic_name: "MacBook Pro Microphone".to_string(),
            privacy_paused: false,
            transcript_rows: vec![mimir_core::TranscriptRowSnapshot {
                utterance_id: uid,
                badge: "You".to_string(),
                text: GuardedText::__new_from_speech_guard(
                    "Hey Mimir, check my calendar".to_string(),
                    Vec::new(),
                ),
                is_partial: false,
            }],
            interpretations: vec!["Checking calendar".to_string()],
            assistant_replies: vec!["Next meeting is at 2 PM.".to_string()],
            ..UiSnapshot::default()
        };

        hud.hydrate_from_snapshot(&snap);

        assert_eq!(hud.active_mic_name, "MacBook Pro Microphone");
        assert_eq!(hud.timeline.len(), 2);
        assert_eq!(hud.timeline[0].utterances.len(), 1);
        assert_eq!(
            hud.timeline[0].utterances[0].words.join(" "),
            "Hey Mimir, check my calendar"
        );
        assert_eq!(
            hud.timeline[1]
                .assistant_replies
                .first()
                .map(|r| r.streamed_text.as_str()),
            Some("Next meeting is at 2 PM.")
        );
    }

    #[test]
    fn menubar_and_hud_build_labels_include_incremental_version_and_time() {
        let info = mimir_core::current_build_info();
        let menubar = menubar_build_label();
        let hud = hud_build_label();
        assert!(menubar.contains(&info.version_tag()), "menubar={menubar}");
        assert!(hud.contains(&info.version_tag()), "hud={hud}");
        assert!(
            menubar.contains('·'),
            "menubar should separate version and local time: {menubar}"
        );
        assert!(
            hud.contains('·'),
            "hud should separate version and local time: {hud}"
        );
    }

    #[test]
    fn hud_tracks_live_telemetry_and_runtime_audio_tuning_across_hydration() {
        let mut hud = HudStateModel {
            visible: true,
            ..Default::default()
        };
        hud.apply_event(MimirEvent::Audio(AudioEvent::Telemetry {
            rms_db: -39.5,
            vad_probability: 0.42,
            is_speech: true,
        }));
        assert!((hud.last_rms_db - (-39.5)).abs() < 0.01);
        assert!((hud.last_vad_prob - 0.42).abs() < 0.001);

        let soft = RuntimeAudioTuning::preset_soft_desk();
        hud.apply_event(MimirEvent::AudioTuningUpdated(soft.clone()));
        assert_eq!(hud.audio_tuning, soft);

        let snap = UiSnapshot {
            audio_tuning: RuntimeAudioTuning::preset_long_thoughts(),
            brain_tuning: RuntimeBrainTuning::preset_deep_meeting(),
            ..UiSnapshot::default()
        };
        hud.hydrate_from_snapshot(&snap);
        assert_eq!(hud.audio_tuning, RuntimeAudioTuning::preset_long_thoughts());
        assert_eq!(hud.brain_tuning, RuntimeBrainTuning::preset_deep_meeting());

        hud.apply_event(MimirEvent::BrainTuningUpdated(
            RuntimeBrainTuning::preset_laser_focus(),
        ));
        assert_eq!(hud.brain_tuning, RuntimeBrainTuning::preset_laser_focus());

        let conv = ConversationState {
            short_term_topic: "Checking VAD hangover".to_string(),
            long_term_theme: "Mimir Voice Pipeline".to_string(),
            long_term_anchors: vec!["Mimir".to_string(), "VAD".to_string()],
            theme_stability: ThemeStability::Anchored,
            revision: 3,
            ..ConversationState::default()
        };
        hud.apply_event(MimirEvent::Brain(BrainEvent::ConversationStateUpdated(
            Box::new(conv.clone()),
        )));
        assert_eq!(hud.conversation_state, conv);
    }
}
