//! `mimir-context`: Situational context correlation (Google Calendar + Google Meet + Granola)
//! and layered side-channel Addressing Fusion (`SPEC-03`, `ADR-005`, `AC-008`–`AC-011`).

pub mod calendar;

pub use calendar::{
    correlate_meeting_window, CalendarEventInfo, CalendarEventSource, CalendarMeetingWindow,
    CalendarProbe, MeetingWindowState, CALENDAR_PROBE_SOURCE_ID, MEETING_UPCOMING_LEAD_MS,
};

use anyhow::Result;
use mimir_core::{
    ActiveMeeting, AddressingClass, AddressingDecision, ContextMode, ContextProbe, EventBus,
    GuardedText, MeetingPlatform, MimirEvent, MuteState, PartialContextSignal, SessionId,
    SignalConfidence, SituationalContext, SkillSummary, UtteranceId,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

const WAKE_PREFIXES: &[&str] = &[
    "hey mimir",
    "ok mimir",
    "okay mimir",
    "and mimir",
    "and mira",
    "hey mira",
    "mimir",
    "minmir",
    "memir",
    "meemir",
    "mamira",
    "mamiira",
    "mimer",
    "mira",
    "mirror",
];

const POLITE_FILLERS: &[&str] = &[
    "can you please ",
    "could you please ",
    "would you please ",
    "can you ",
    "could you ",
    "would you ",
    "please ",
];

const IMPERATIVE_PREFIXES: &[&str] = &[
    "show me ",
    "search for ",
    "pull up ",
    "bring up ",
    "open ",
    "find ",
    "search ",
    "look up ",
    "google ",
    "check my ",
    "what context ",
    "catch me up ",
    "what did ",
    "what else can you ",
];

pub struct ContextEngine {
    probes: Vec<Arc<dyn ContextProbe>>,
    current: RwLock<SituationalContext>,
    active_session_id: RwLock<Option<SessionId>>,
    last_call_ended_ms: RwLock<Option<i64>>,
    hotkey_armed: AtomicBool,
    bus: EventBus,
}

impl ContextEngine {
    pub fn new(probes: Vec<Arc<dyn ContextProbe>>, bus: EventBus) -> Self {
        Self {
            probes,
            current: RwLock::new(SituationalContext::default()),
            active_session_id: RwLock::new(None),
            last_call_ended_ms: RwLock::new(None),
            hotkey_armed: AtomicBool::new(false),
            bus,
        }
    }

    pub fn arm_push_to_talk_hotkey(&self) {
        self.hotkey_armed.store(true, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> SituationalContext {
        self.current.read().expect("ctx lock").clone()
    }

    pub fn inject_signal(&self, signals: &[PartialContextSignal], now_ms: i64) -> SituationalContext {
        let mut in_call = false;
        let mut platform = MeetingPlatform::Unknown;
        let mut mute_state = MuteState::Unknown;
        let mut mute_confidence = SignalConfidence::Unknown;
        let mut mute_source = "none".to_string();
        let mut title: Option<String> = None;
        let mut meeting_url: Option<String> = None;
        let mut attendees: Vec<String> = Vec::new();
        let mut granola_active = false;
        let mut granola_id: Option<String> = None;
        let mut scheduled_end_ms: Option<i64> = None;
        let mut calendar_scheduled = false;

        for sig in signals {
            if sig.in_call == Some(true) {
                in_call = true;
            }
            if let Some(p) = sig.platform {
                if p != MeetingPlatform::Unknown {
                    platform = p;
                }
            }
            if let (Some(ms), Some(conf)) = (sig.mute_state, sig.mute_confidence) {
                if conf >= mute_confidence && ms != MuteState::Unknown {
                    mute_state = ms;
                    mute_confidence = conf;
                    mute_source = sig.source_id.clone();
                }
            }
            if let Some(t) = &sig.meeting_title {
                if title.is_none() || sig.source_id.contains("calendar") {
                    title = Some(t.clone());
                }
                if sig.source_id.contains("calendar") {
                    calendar_scheduled = true;
                }
            }
            if sig.meeting_url.is_some() {
                meeting_url = sig.meeting_url.clone();
            }
            for a in &sig.attendees {
                if !attendees.contains(a) {
                    attendees.push(a.clone());
                }
            }
            if sig.granola_active == Some(true) {
                granola_active = true;
            }
            if sig.granola_meeting_id.is_some() {
                granola_id = sig.granola_meeting_id.clone();
            }
            if sig.scheduled_end_ms.is_some() {
                scheduled_end_ms = sig.scheduled_end_ms;
            }
        }

        let prev = self.current.read().expect("ctx lock").clone();
        let was_in_call = matches!(
            prev.mode,
            ContextMode::InMeetingMuted | ContextMode::InMeetingUnmuted
        );

        let mode = if in_call {
            *self.last_call_ended_ms.write().expect("lock") = None;
            match mute_state {
                MuteState::Muted => ContextMode::InMeetingMuted,
                MuteState::Unmuted | MuteState::Unknown => ContextMode::InMeetingUnmuted,
            }
        } else if was_in_call {
            *self.last_call_ended_ms.write().expect("lock") = Some(now_ms);
            ContextMode::MeetingWrapUp
        } else if let Some(ended) = *self.last_call_ended_ms.read().expect("lock") {
            if now_ms - ended < 120_000 {
                ContextMode::MeetingWrapUp
            } else {
                *self.last_call_ended_ms.write().expect("lock") = None;
                ContextMode::SoloAmbient
            }
        } else if calendar_scheduled {
            ContextMode::MeetingUpcoming
        } else {
            ContextMode::SoloAmbient
        };

        let active_meeting = if in_call || mode == ContextMode::MeetingUpcoming {
            let session_id = {
                let mut guard = self.active_session_id.write().expect("lock");
                guard.get_or_insert_with(SessionId::new).clone()
            };
            Some(ActiveMeeting {
                session_id,
                title: title.unwrap_or_else(|| "Active Call".to_string()),
                attendees,
                meeting_url,
                platform,
                granola_meeting_id: granola_id,
                started_at_ms: prev
                    .active_meeting
                    .as_ref()
                    .map(|m| m.started_at_ms)
                    .unwrap_or(now_ms),
                scheduled_end_ms,
            })
        } else {
            if mode == ContextMode::SoloAmbient {
                *self.active_session_id.write().expect("lock") = None;
            }
            None
        };

        let next = SituationalContext {
            mode,
            active_meeting,
            mute_state,
            mute_confidence,
            mute_source,
            granola_active,
            updated_at_ms: now_ms,
        };

        let changed = next.mode != prev.mode
            || next.mute_state != prev.mute_state
            || next.granola_active != prev.granola_active
            || next.active_meeting != prev.active_meeting;

        *self.current.write().expect("ctx lock") = next.clone();
        if changed {
            self.bus.publish(MimirEvent::ContextChanged(next.clone()));
        }
        next
    }

    pub async fn refresh(&self, now_ms: i64) -> Result<SituationalContext> {
        let mut signals = Vec::with_capacity(self.probes.len());
        for probe in &self.probes {
            if let Ok(sig) = probe.poll_context(now_ms).await {
                signals.push(sig);
            }
        }
        Ok(self.inject_signal(&signals, now_ms))
    }

    /// Computes explainable `AddressingDecision` (`SPEC-03` §5, `AC-009`–`AC-011`).
    pub fn classify_utterance(
        &self,
        utterance_id: &UtteranceId,
        text: &GuardedText,
        skills: &[SkillSummary],
    ) -> AddressingDecision {
        let ctx = self.snapshot();
        let mut score = 0.0f32;
        let mut reasons = Vec::new();
        let mut matched_skill_id: Option<String> = None;

        // 1. Explicit hotkey override (`REQ-CTX-05`, `AC-011`).
        if self.hotkey_armed.swap(false, Ordering::Relaxed) {
            let dec = AddressingDecision {
                utterance_id: utterance_id.clone(),
                classification: AddressingClass::DirectToMimir,
                score: 1.0,
                matched_skill_id: match_skill_trigger(text.as_str(), skills),
                reasons: vec!["hotkey_override".to_string()],
            };
            self.bus.publish(MimirEvent::Addressing(dec.clone()));
            return dec;
        }

        let clean = text
            .as_str()
            .trim()
            .trim_start_matches(|c: char| c.is_ascii_punctuation())
            .to_ascii_lowercase();

        // 2. Wake phrase check (`"Mimir, ..."` + Whisper phonetic variants like `"Minmir"`, `"Mira"`).
        let mut post_wake = clean.as_str();
        let mut has_wake = false;
        for wake in WAKE_PREFIXES {
            if let Some(rest) = clean.strip_prefix(wake) {
                if rest.is_empty()
                    || rest.starts_with(|c: char| c.is_whitespace() || c.is_ascii_punctuation())
                {
                    has_wake = true;
                    post_wake =
                        rest.trim_start_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace());
                    score += 0.78;
                    reasons.push(format!("wake_phrase:{wake}"));
                    break;
                }
            }
        }
        // Strip polite conversational fillers (`"can you ..."`, `"please ..."`).
        for filler in POLITE_FILLERS {
            if let Some(rest) = post_wake.strip_prefix(filler) {
                post_wake = rest.trim_start();
                break;
            }
        }

        // Check registered verbal skill triggers (`SPEC-10`).
        if let Some(skill_id) = match_skill_trigger(post_wake, skills) {
            matched_skill_id = Some(skill_id.clone());
            if has_wake {
                score += 0.20;
                reasons.push(format!("verbal_skill:{skill_id}"));
            }
        }

        // 3. Conference mute state adjustment (`ADR-005`, `AC-009`, `AC-010`).
        match ctx.mode {
            ContextMode::InMeetingMuted => {
                if ctx.mute_confidence >= SignalConfidence::Medium {
                    score += 0.40;
                    reasons.push("conference_muted_boost".to_string());
                }
            }
            ContextMode::InMeetingUnmuted if !has_wake => {
                score -= 0.35;
                reasons.push("conference_unmuted_guard".to_string());
            }
            _ => {}
        }

        // 4. Pragmatic / assistant imperative intent (`"pull up..."`, `"show me..."`, etc.).
        if IMPERATIVE_PREFIXES.iter().any(|p| post_wake.starts_with(p)) {
            score += 0.42;
            reasons.push("imperative_assistant_intent".to_string());
            if matched_skill_id.is_none() {
                matched_skill_id = match_skill_trigger(post_wake, skills);
            }
        } else if post_wake.ends_with('?') && (has_wake || ctx.mode == ContextMode::InMeetingMuted) {
            score += 0.25;
            reasons.push("question_while_attentive".to_string());
        }

        let clamped = score.clamp(0.0, 1.0);
        let classification = if clamped >= 0.75 {
            AddressingClass::DirectToMimir
        } else if clamped >= 0.45 {
            AddressingClass::UncertainAsk
        } else {
            match ctx.mode {
                ContextMode::InMeetingMuted => AddressingClass::AmbientThought,
                ContextMode::InMeetingUnmuted => AddressingClass::MeetingSpeech,
                _ => AddressingClass::SoloSpeech,
            }
        };

        let decision = AddressingDecision {
            utterance_id: utterance_id.clone(),
            classification,
            score: clamped,
            matched_skill_id,
            reasons,
        };
        self.bus.publish(MimirEvent::Addressing(decision.clone()));
        decision
    }
}

pub fn match_skill_trigger(normalized_lower: &str, skills: &[SkillSummary]) -> Option<String> {
    for skill in skills {
        for pattern in &skill.voice_triggers {
            let pat_lower = pattern.to_ascii_lowercase();
            let prefix = pat_lower
                .split("{query}")
                .next()
                .unwrap_or(&pat_lower)
                .trim();
            if !prefix.is_empty() && normalized_lower.starts_with(prefix) {
                return Some(skill.id.clone());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use mimir_core::config::GuardConfig;
    use mimir_core::{PermissionTier, SkillExecutionMode};
    use mimir_guard::SpeechGuard;

    fn sample_skills() -> Vec<SkillSummary> {
        vec![
            SkillSummary {
                id: "show-me-web-search".to_string(),
                name: "show-me-web-search".to_string(),
                description: "Google search".to_string(),
                voice_triggers: vec!["show me {query}".to_string()],
                execution_mode: SkillExecutionMode::FastAction,
                permission_tier: PermissionTier::Tier1LocalOpen,
            },
            SkillSummary {
                id: "open-workspace-or-note".to_string(),
                name: "open-workspace-or-note".to_string(),
                description: "Open sheet/doc/note".to_string(),
                voice_triggers: vec!["pull up {query}".to_string(), "open {query}".to_string()],
                execution_mode: SkillExecutionMode::FastAction,
                permission_tier: PermissionTier::Tier1LocalOpen,
            },
        ]
    }

    #[test]
    fn correlates_meeting_and_enforces_mute_vs_unmute_addressing_ac008_ac009_ac010_ac011() {
        let bus = EventBus::default();
        let guard = SpeechGuard::new(GuardConfig::default());
        let engine = ContextEngine::new(Vec::new(), bus);
        let skills = sample_skills();

        // AC-008: Calendar + Google Meet (Muted) + Granola correlates cleanly.
        let ctx = engine.inject_signal(
            &[
                PartialContextSignal {
                    source_id: "google-calendar".to_string(),
                    meeting_title: Some("Q3 Sync".to_string()),
                    attendees: vec!["kelly@example.com".to_string()],
                    ..Default::default()
                },
                PartialContextSignal {
                    source_id: "meet-extension".to_string(),
                    in_call: Some(true),
                    platform: Some(MeetingPlatform::GoogleMeet),
                    mute_state: Some(MuteState::Muted),
                    mute_confidence: Some(SignalConfidence::High),
                    granola_active: Some(true),
                    ..Default::default()
                },
            ],
            1_000,
        );
        assert_eq!(ctx.mode, ContextMode::InMeetingMuted);
        assert!(ctx.granola_active);

        // AC-009: Muted side-channel imperative speech triggers DirectToMimir without wake word!
        let txt_muted = guard.sanitize_outbound("pull up the enablement spreadsheet");
        let dec_muted = engine.classify_utterance(&UtteranceId::new(), &txt_muted, &skills);
        assert_eq!(dec_muted.classification, AddressingClass::DirectToMimir);
        assert!(dec_muted.score >= 0.75);

        // AC-010: Unmuted meeting speech mentioning spreadsheet stays MeetingSpeech (< 0.45)!
        engine.inject_signal(
            &[PartialContextSignal {
                source_id: "meet-extension".to_string(),
                in_call: Some(true),
                platform: Some(MeetingPlatform::GoogleMeet),
                mute_state: Some(MuteState::Unmuted),
                mute_confidence: Some(SignalConfidence::High),
                ..Default::default()
            }],
            2_000,
        );
        let txt_unmuted =
            guard.sanitize_outbound("yeah let's review that spreadsheet next Tuesday");
        let dec_unmuted = engine.classify_utterance(&UtteranceId::new(), &txt_unmuted, &skills);
        assert_eq!(dec_unmuted.classification, AddressingClass::MeetingSpeech);
        assert!(dec_unmuted.score < 0.45);

        // AC-011: Probe degradation (mute Unknown) still responds to wake phrase & hotkey!
        engine.inject_signal(&[], 200_000);
        let txt_wake = guard.sanitize_outbound("Mimir, show me Rust Dioxus docs");
        let dec_wake = engine.classify_utterance(&UtteranceId::new(), &txt_wake, &skills);
        assert_eq!(dec_wake.classification, AddressingClass::DirectToMimir);
        assert_eq!(
            dec_wake.matched_skill_id.as_deref(),
            Some("show-me-web-search")
        );
    }
}
