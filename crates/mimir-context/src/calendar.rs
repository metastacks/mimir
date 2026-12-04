//! Calendar meeting-window correlation (`SPEC-03` §4, `REQ-CTX-06`).
//!
//! [`CalendarMeetingWindow`] classifies a snapshot of upcoming Calendar events
//! against the current time: an event starting within [`MEETING_UPCOMING_LEAD_MS`]
//! (or already in progress) yields a `google-calendar` [`PartialContextSignal`]
//! that flips [`ContextMode`](mimir_core::ContextMode) to `MeetingUpcoming` and
//! merges the meeting title, attendees, and conference URL into
//! [`SituationalContext`](mimir_core::SituationalContext).
//!
//! The event data itself arrives through the [`CalendarEventSource`] async trait so
//! `mimir-context` stays decoupled from concrete connectors (`SPEC-00` §4 crate
//! DAG): `mimir-connectors`' in-process `google-workspace` Calendar
//! `events.list` helper is the production source, while tests inject fixtures.

use anyhow::Result;
use async_trait::async_trait;
use mimir_core::{ContextProbe, MeetingPlatform, PartialContextSignal};
use std::sync::Arc;

/// `ContextProbe` id (and `PartialContextSignal::source_id`) for the Calendar probe.
pub const CALENDAR_PROBE_SOURCE_ID: &str = "google-calendar";

/// Lead time before a Calendar event start at which the context engine flips from
/// `SoloAmbient` to `MeetingUpcoming` (`SPEC-03` §4: `<= 10 min`).
pub const MEETING_UPCOMING_LEAD_MS: i64 = 10 * 60 * 1000;

/// Minimal, framework-neutral snapshot of one Calendar event — exactly the fields
/// needed for meeting-window correlation (populated from the connector's
/// `Calendar.events.list` records).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarEventInfo {
    pub id: String,
    pub title: String,
    /// Event start in epoch milliseconds.
    pub start_ms: i64,
    /// Event end in epoch milliseconds.
    pub end_ms: i64,
    /// Attendee emails (declined attendees already filtered by the source).
    pub attendees: Vec<String>,
    /// Meet / Zoom / Teams conference URL when the event carries one.
    pub meeting_url: Option<String>,
}

impl CalendarEventInfo {
    /// Classifies `now_ms` against this event's correlation window:
    /// - `start - MEETING_UPCOMING_LEAD_MS <= now < start` -> `Upcoming`
    /// - `start <= now < end` -> `Active`
    /// - otherwise (too far out, or already ended) -> `None`
    pub fn window_state(&self, now_ms: i64) -> Option<MeetingWindowState> {
        if now_ms < self.start_ms {
            let starts_in_ms = self.start_ms - now_ms;
            (starts_in_ms <= MEETING_UPCOMING_LEAD_MS).then_some(MeetingWindowState::Upcoming {
                starts_in_ms,
            })
        } else if now_ms < self.end_ms {
            Some(MeetingWindowState::Active {
                remaining_ms: self.end_ms - now_ms,
            })
        } else {
            None
        }
    }
}

/// Whether a correlated Calendar event is upcoming or already active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeetingWindowState {
    /// The event starts within [`MEETING_UPCOMING_LEAD_MS`] but has not begun.
    Upcoming {
        /// Milliseconds until the event starts (`> 0`).
        starts_in_ms: i64,
    },
    /// `now` lies within `[start, end)`.
    Active {
        /// Milliseconds until the event ends (`> 0`).
        remaining_ms: i64,
    },
}

/// A Calendar event correlated against `now` (`SPEC-03` §4 correlation logic).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarMeetingWindow {
    pub event: CalendarEventInfo,
    pub state: MeetingWindowState,
}

impl CalendarMeetingWindow {
    pub fn is_active(&self) -> bool {
        matches!(self.state, MeetingWindowState::Active { .. })
    }

    /// Milliseconds until the event starts; `None` when already active.
    pub fn starts_in_ms(&self) -> Option<i64> {
        match self.state {
            MeetingWindowState::Upcoming { starts_in_ms } => Some(starts_in_ms),
            MeetingWindowState::Active { .. } => None,
        }
    }

    /// Converts the window into the `google-calendar` partial signal consumed by
    /// [`ContextEngine::inject_signal`](crate::ContextEngine::inject_signal):
    /// the meeting title + attendees + conference URL merge into
    /// `SituationalContext.active_meeting`, and (absent a live call probe) the
    /// calendar-scheduled flag drives `ContextMode::MeetingUpcoming`.
    pub fn to_partial_signal(&self) -> PartialContextSignal {
        PartialContextSignal {
            source_id: CALENDAR_PROBE_SOURCE_ID.to_string(),
            meeting_title: Some(self.event.title.clone()),
            meeting_url: self.event.meeting_url.clone(),
            attendees: self.event.attendees.clone(),
            scheduled_end_ms: Some(self.event.end_ms),
            platform: self.platform_hint(),
            ..Default::default()
        }
    }

    /// Derives a meeting platform hint from the conference URL so the fused
    /// `ActiveMeeting` carries the expected platform even before a Meet probe fires.
    fn platform_hint(&self) -> Option<MeetingPlatform> {
        let url = self.event.meeting_url.as_deref()?;
        if url.contains("meet.google.com") {
            Some(MeetingPlatform::GoogleMeet)
        } else if url.contains("zoom.us") {
            Some(MeetingPlatform::Zoom)
        } else {
            None
        }
    }
}

/// Selects the single most relevant meeting window for `now_ms`:
/// active events win over upcoming ones; among upcoming events the next-starting
/// wins, and among overlapping active events the most recently started wins.
/// Returns `None` when every event is either more than
/// [`MEETING_UPCOMING_LEAD_MS`] away or already finished.
pub fn correlate_meeting_window(
    events: &[CalendarEventInfo],
    now_ms: i64,
) -> Option<CalendarMeetingWindow> {
    let mut best: Option<CalendarMeetingWindow> = None;
    for event in events {
        let Some(state) = event.window_state(now_ms) else {
            continue;
        };
        let candidate = CalendarMeetingWindow {
            event: event.clone(),
            state,
        };
        let replace = match (&best, &candidate.state) {
            (None, _) => true,
            (Some(current), MeetingWindowState::Active { .. }) => match current.state {
                MeetingWindowState::Upcoming { .. } => true,
                MeetingWindowState::Active { .. } => {
                    candidate.event.start_ms > current.event.start_ms
                }
            },
            (Some(current), MeetingWindowState::Upcoming { .. }) => match current.state {
                MeetingWindowState::Active { .. } => false,
                MeetingWindowState::Upcoming { .. } => {
                    candidate.event.start_ms < current.event.start_ms
                }
            },
        };
        if replace {
            best = Some(candidate);
        }
    }
    best
}

/// Async source of upcoming/active Calendar events. The production implementation
/// lives in `mimir-connectors` (in-process `google-workspace` `events.list`,
/// `SPEC-05` §4); tests and the replay harness inject fixtures.
#[async_trait]
pub trait CalendarEventSource: Send + Sync {
    async fn fetch_upcoming_events(&self, now_ms: i64) -> Result<Vec<CalendarEventInfo>>;
}

/// `ContextProbe` adapter that fuses Calendar events into `SituationalContext`
/// (`SPEC-03` §3 signal table, Google Calendar row).
pub struct CalendarProbe {
    source: Arc<dyn CalendarEventSource>,
}

impl CalendarProbe {
    pub fn new(source: Arc<dyn CalendarEventSource>) -> Self {
        Self { source }
    }
}

#[async_trait]
impl ContextProbe for CalendarProbe {
    fn id(&self) -> &str {
        CALENDAR_PROBE_SOURCE_ID
    }

    async fn poll_context(&self, now_ms: i64) -> Result<PartialContextSignal> {
        // Degrade safely (`REQ-CTX-06`): a Calendar API hiccup must never take the
        // context engine down — log it and emit a benign empty signal.
        let events = match self.source.fetch_upcoming_events(now_ms).await {
            Ok(events) => events,
            Err(err) => {
                tracing::warn!("calendar event source failed, degrading probe: {err:#}");
                Vec::new()
            }
        };
        Ok(correlate_meeting_window(&events, now_ms)
            .map(|window| window.to_partial_signal())
            .unwrap_or_else(|| PartialContextSignal {
                source_id: CALENDAR_PROBE_SOURCE_ID.to_string(),
                ..Default::default()
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ContextEngine;
    use mimir_core::{ContextMode, EventBus};
    use std::sync::Mutex;

    fn event(id: &str, start_offset_ms: i64, duration_ms: i64) -> CalendarEventInfo {
        CalendarEventInfo {
            id: id.to_string(),
            title: format!("Meeting {id}"),
            start_ms: 1_000_000 + start_offset_ms,
            end_ms: 1_000_000 + start_offset_ms + duration_ms,
            attendees: vec!["kelly@example.com".to_string()],
            meeting_url: Some("https://meet.google.com/qbr-9".to_string()),
        }
    }

    #[test]
    fn window_state_classifies_lead_active_and_expired() {
        let ev = event("qbr", 0, 30 * 60 * 1000);
        let t0 = ev.start_ms;

        // 15 minutes out: outside the 10-minute lead -> no window yet.
        assert_eq!(ev.window_state(t0 - 15 * 60 * 1000), None);
        // Exactly 10 minutes out: within the lead.
        assert_eq!(
            ev.window_state(t0 - MEETING_UPCOMING_LEAD_MS),
            Some(MeetingWindowState::Upcoming {
                starts_in_ms: MEETING_UPCOMING_LEAD_MS
            })
        );
        // 1 ms before start: upcoming.
        assert_eq!(
            ev.window_state(t0 - 1),
            Some(MeetingWindowState::Upcoming { starts_in_ms: 1 })
        );
        // Mid-meeting: active.
        assert_eq!(
            ev.window_state(t0 + 60 * 1000),
            Some(MeetingWindowState::Active {
                remaining_ms: 29 * 60 * 1000
            })
        );
        // At the end boundary and after: expired.
        assert_eq!(ev.window_state(ev.end_ms), None);
        assert_eq!(ev.window_state(ev.end_ms + 1), None);
    }

    #[test]
    fn correlate_prefers_active_over_upcoming_and_next_start_among_upcoming() {
        let now = 1_000_000;
        let far = event("far", 60 * 60 * 1000, 30 * 60 * 1000); // 1h out: ignored
        let next = event("next", 5 * 60 * 1000, 30 * 60 * 1000); // in 5 min
        let later = event("later", 8 * 60 * 1000, 30 * 60 * 1000); // in 8 min
        let live_old = event("live-old", -30 * 60 * 1000, 60 * 60 * 1000); // started 30 min ago
        let live_new = event("live-new", -10 * 60 * 1000, 45 * 60 * 1000); // started 10 min ago

        // Active beats upcoming; most recently started active wins.
        let win = correlate_meeting_window(
            &[far.clone(), next.clone(), later.clone(), live_old, live_new],
            now,
        )
        .unwrap();
        assert!(win.is_active());
        assert_eq!(win.event.id, "live-new");
        assert_eq!(win.starts_in_ms(), None);

        // Without an active event, the earliest-starting upcoming event wins.
        let win = correlate_meeting_window(&[far.clone(), later, next], now).unwrap();
        assert!(!win.is_active());
        assert_eq!(win.event.id, "next");
        assert_eq!(win.starts_in_ms(), Some(5 * 60 * 1000));

        // Nothing within the lead window -> None.
        assert_eq!(correlate_meeting_window(&[far], now), None);
        assert_eq!(correlate_meeting_window(&[], now), None);
    }

    struct FixtureSource {
        events: Mutex<Vec<CalendarEventInfo>>,
    }

    #[async_trait]
    impl CalendarEventSource for FixtureSource {
        async fn fetch_upcoming_events(&self, _now_ms: i64) -> Result<Vec<CalendarEventInfo>> {
            Ok(self.events.lock().unwrap().clone())
        }
    }

    struct FailingSource;

    #[async_trait]
    impl CalendarEventSource for FailingSource {
        async fn fetch_upcoming_events(&self, _now_ms: i64) -> Result<Vec<CalendarEventInfo>> {
            anyhow::bail!("calendar API hiccup")
        }
    }

    #[tokio::test]
    async fn calendar_probe_drives_meeting_upcoming_and_active_merge() {
        let now = 1_000_000;
        let source = Arc::new(FixtureSource {
            events: Mutex::new(vec![event("qbr", 5 * 60 * 1000, 30 * 60 * 1000)]),
        });
        let probe = Arc::new(CalendarProbe::new(source));
        assert_eq!(probe.id(), CALENDAR_PROBE_SOURCE_ID);

        let engine = ContextEngine::new(vec![probe], EventBus::default());

        // Event starting in 5 minutes (<= 10 min lead) -> MeetingUpcoming with the
        // calendar title + attendees already merged into SituationalContext.
        let ctx = engine.refresh(now).await.unwrap();
        assert_eq!(ctx.mode, ContextMode::MeetingUpcoming);
        let meeting = ctx.active_meeting.as_ref().expect("meeting scaffold");
        assert_eq!(meeting.title, "Meeting qbr");
        assert_eq!(meeting.attendees, vec!["kelly@example.com"]);
        assert_eq!(meeting.meeting_url.as_deref(), Some("https://meet.google.com/qbr-9"));
        assert_eq!(meeting.platform, MeetingPlatform::GoogleMeet);
        assert_eq!(meeting.scheduled_end_ms, Some(now + 35 * 60 * 1000));

        // Event now active (call not yet detected): title & attendees stay merged.
        let ctx = engine
            .refresh(now + 6 * 60 * 1000)
            .await
            .unwrap();
        assert_eq!(ctx.mode, ContextMode::MeetingUpcoming);
        let meeting = ctx.active_meeting.as_ref().expect("meeting scaffold");
        assert_eq!(meeting.title, "Meeting qbr");
        assert_eq!(meeting.scheduled_end_ms, Some(now + 35 * 60 * 1000));

        // Event finished: back to SoloAmbient with no meeting.
        let ctx = engine
            .refresh(now + 60 * 60 * 1000)
            .await
            .unwrap();
        assert_eq!(ctx.mode, ContextMode::SoloAmbient);
        assert!(ctx.active_meeting.is_none());
    }

    #[tokio::test]
    async fn calendar_probe_degrades_gracefully_on_source_error() {
        let engine = ContextEngine::new(
            vec![Arc::new(CalendarProbe::new(Arc::new(FailingSource)))],
            EventBus::default(),
        );
        let ctx = engine.refresh(1_000_000).await.unwrap();
        assert_eq!(ctx.mode, ContextMode::SoloAmbient);
        assert!(ctx.active_meeting.is_none());
    }

    #[test]
    fn partial_signal_carries_calendar_source_id_and_platform_hint() {
        let win = correlate_meeting_window(
            &[event("zoomie", 0, 30 * 60 * 1000)],
            1_000_000 + 60 * 1000,
        )
        .unwrap();
        let sig = win.to_partial_signal();
        assert_eq!(sig.source_id, CALENDAR_PROBE_SOURCE_ID);
        assert_eq!(sig.meeting_title.as_deref(), Some("Meeting zoomie"));
        assert_eq!(sig.platform, Some(MeetingPlatform::GoogleMeet));
        assert_eq!(sig.scheduled_end_ms, Some(1_000_000 + 30 * 60 * 1000));
        assert!(sig.in_call.is_none());
    }
}
