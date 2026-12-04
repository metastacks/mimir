---
id: SPEC-03
title: Context Awareness, Mute Detection & Addressing
status: verified
phase: mvp
depends_on:
  - SPEC-00
  - SPEC-02
crates:
  - mimir-context
  - mimir-platform
acceptance_criteria:
  - AC-008
  - AC-009
  - AC-010
  - AC-011
---

# SPEC-03: Context Awareness, Mute Detection & Addressing

## 1. Purpose

Give Mimir real-time situational awareness of **why** audio is occurring (e.g., scheduled meeting vs. solo deep work) and **who** you are speaking to. In particular, when you are attending a conference call (with Granola capturing the meeting) and you are **muted on the conference**, your microphone still feeds Mimir — creating a seamless voice side-channel where Mimir pays heightened attention to distinguish side-channel requests directed at Mimir from normal meeting speech.

---

## 2. Requirements

- `REQ-CTX-01`: Mimir MUST fuse multiple asynchronous context signals (Calendar schedule, active conferencing app/browser tab, Granola active meeting metadata, and OS microphone activity) into a single canonical `SituationalContext` state.
- `REQ-CTX-02`: Mimir MUST detect conference mute state on macOS for the selected MVP meeting stack (**Google Meet in Chrome / Brave / Arc**, plus OS/hardware mute fallback; Zoom/Slack/Teams deferred to Post-MVP) and attach an explicit `Confidence` level (`High | Medium | Low | Unknown`) so UI probes degrade safely.
- `REQ-CTX-03`: When Granola is actively recording/tracking the current meeting, Mimir MUST recognize Granola as the primary meeting scribe, avoid duplicating full meeting-note responsibilities, and instead focus on live personal context, side-channel interaction, and ambient knowledge lookup.
- `REQ-CTX-04`: Every finalized utterance MUST receive an `AddressingDecision` (`DirectToMimir`, `MeetingSpeech`, `AmbientThought`, `UncertainAsk`) with explainable signal weights and optional `matched_skill_id` (`SPEC-10`) logged for debugging and tuning.
- `REQ-CTX-05`: Mimir MUST support a global keyboard shortcut (configurable, e.g., `⌥ + Space` or double-tap modifier) and explicit wake/skill phrases (`"Mimir, ..."`, `"Mimir, show me ..."`) as deterministic overrides that always work even if mute detection is unavailable.
- `REQ-CTX-06`: Calendar correlation MUST use a **10-minute upcoming lead window**: an event starting within `<= 10 min` (or already in progress) emits a `google-calendar` probe signal (`mimir-context::CalendarMeetingWindow` / `CalendarProbe`) that flips `SoloAmbient -> MeetingUpcoming`, and an **active window** (`start <= now < end`) merges the event title, attendees, and conference URL (with a Meet/Zoom platform hint) into `SituationalContext.active_meeting`. Events further than 10 minutes out or already finished MUST NOT emit a signal, and Calendar API failures MUST degrade gracefully to a benign empty signal.

---

## 3. Situational Context Signal Probes (MVP Scope: Google Meet + Calendar + Granola)

Each probe runs inside `mimir-platform` (behind an OS-agnostic `ContextProbe` trait) on event-driven hooks or low-frequency timers so polling overhead remains negligible:

| Signal Source | Mechanism (macOS MVP) | Cadence / Trigger | Output Fields |
|---|---|---|---|
| **Google Calendar** | In-process `google-workspace` crate (`SPEC-05`) feeding `mimir-context::CalendarProbe` (a `ContextProbe` adapter over the `CalendarMeetingWindow` correlation helper, `REQ-CTX-06`) | Every 5 min + local timer at event boundaries | `meeting_title`, `start/end`, `attendees[]`, `meeting_url`, `agenda_snippet` |
| **Active App / Window** | `NSWorkspace` active app + window metadata | Event-driven on app switch + 3 s poll while in meeting | `frontmost_app`, `window_title`, `active_meeting_app` |
| **Google Meet (Chrome / Brave / Arc)** | **Primary (Recommended)**: Lightweight MV3 companion browser extension pushing Meet URL + mic button state over `127.0.0.1` WebSocket/Native Messaging.<br/>**Fallback**: Optional AppleScript tab probe (requires browser *"Allow JS from Apple Events"*). | Push-on-change (extension) or 2 s poll only when Chromium browser running | `meet_code`, `tab_title`, `in_call: bool`, `conf_mute: Muted / Unmuted / Unknown` |
| **Granola Status** | Official Granola MCP (`https://mcp.granola.ai/mcp`) via `rmcp` plugin descriptor + macOS process check | Checked when meeting starts + every 60 s during meeting | `granola_active: bool`, `granola_meeting_id`, `recent_notes_snippet` |
| **OS Mic Activity** | CoreAudio `kAudioDevicePropertyDeviceIsRunningSomewhere` | CoreAudio property listener (0% polling) | `other_app_using_mic: bool` |

> **Deferred to Post-MVP (`ADR-006`)**: Native Zoom desktop Accessibility menu probes, Slack Huddles, Microsoft Teams, and Safari/Firefox probes remain supported by the `ContextProbe` trait boundary and will be added after the Google Meet + Granola MVP is verified.

> **Why a tiny Browser Companion Extension is recommended for Google Meet**: Raw AppleScript JS injection into Chrome requires enabling a global developer flag and breaks on browser permission prompts. A < 100-line zero-permission-creep extension (scoped strictly to `meet.google.com`) pushes exact `muted / unmuted` DOM transitions to Mimir over `127.0.0.1` in real time with **0% polling CPU** and works identically on **Linux**!

---

## 4. Meeting & Context State Machine

```mermaid
stateDiagram-v2
    [*] --> SoloAmbient

    SoloAmbient --> MeetingUpcoming: Calendar event T-10m (REQ-CTX-06)
    MeetingUpcoming --> InMeetingUnmuted: Call app/tab active & unmuted
    MeetingUpcoming --> InMeetingMuted: Call app/tab active & muted
    MeetingUpcoming --> SoloAmbient: Event passed, no call detected

    InMeetingUnmuted --> InMeetingMuted: Conference mute toggled ON
    InMeetingMuted --> InMeetingUnmuted: Conference mute toggled OFF

    InMeetingUnmuted --> MeetingWrapUp: Call ended / tab closed
    InMeetingMuted --> MeetingWrapUp: Call ended / tab closed
    MeetingWrapUp --> SoloAmbient: 2 min cooldown (capture follow-up thoughts)
```

### Correlation Logic
1. If a Calendar event is **upcoming within 10 minutes** (`start - now <= 10 min`, `REQ-CTX-06`), the `google-calendar` probe (`mimir-context::CalendarProbe` over `correlate_meeting_window`) emits a signal that flips the mode to `MeetingUpcoming` and scaffolds `active_meeting` with the event title, attendees, and conference URL (Meet/Zoom platform hint derived from the URL).
2. If a Calendar event is **active** (`now ∈ [start, end]`) **AND** a matching Meet URL / Zoom process / Granola session is detected → **Confirmed Meeting** (`confidence = High`), binding attendees, agenda, and Granola ID into the session; without a detected call the calendar title & attendees stay merged into `SituationalContext.active_meeting` (scheduled-not-joined soft awareness).
3. If a Zoom/Meet call is active with **no** matching calendar event → **Ad-Hoc Meeting** (`confidence = Medium`, title derived from tab/window or Granola).
4. If a Calendar event is scheduled **but** more than 10 minutes out (or already finished), no calendar signal is emitted → **Scheduled-Not-Joined** (remain in `SoloAmbient` with soft awareness).

> `mimir-context::CalendarMeetingWindow` implements this classification: `window_state(now)` returns `Upcoming { starts_in_ms }` for `start - 10 min <= now < start`, `Active { remaining_ms }` for `start <= now < end`, and `None` otherwise. `correlate_meeting_window(events, now)` prefers active events (most recently started) over upcoming ones (earliest starting). Calendar API failures degrade to a benign empty probe signal (`REQ-CTX-02`-style safe degradation).

---

## 5. Direct-Address & Side-Channel Attention Fusion (`ADR-005`)

The central UX challenge: **How does Mimir know you are talking to Mimir rather than talking in a meeting or thinking aloud?**

Mimir computes a transparent `addressing_score ∈ [0.0, 1.0]` for every finalized utterance by fusing four orthogonal signals:

| Signal | Weight / Rule | Rationale |
|---|---|---|
| **1. Explicit Hotkey / UI Push-to-Talk** | Override → `1.0` (`DirectToMimir`) | 100% deterministic user intent. |
| **2. Wake Phrase + Verbal Skill Trigger (`"Mimir, show me..."`)** | `+0.75` wake phrase (including Whisper phonetic homophones: *Mimir / Minmir / Memir / Mamira / Mira / Mirror*, plus stripping polite fillers like *"can you please..."* and `+0.20` bonus when followed by a registered `voice_trigger` from `SPEC-10`, e.g., `"show me {query}"`, `"search for {query}"`) | Natural explicit invocation of Mimir and recognized skills anywhere, muted or not. |
| **3. Conference Mute State (`InMeetingMuted`)** | `+0.40` (when `mute_confidence == High`)<br/>`-0.35` penalty when `InMeetingUnmuted` (unless wake phrase or hotkey present) | Speaking clearly while *muted* in an active Google Meet call is a strong side-channel signal; speaking while *unmuted* is almost always addressed to meeting participants. |
| **4. Pragmatic / Skill Intent (Fast Classifier)** | `+0.00` to `+0.45` | Detects 2nd-person assistant or skill phrasing (*"show me..."*, *"pull up..."*, *"find that sheet..."*, *"check my email from..."*) vs. conversational meeting dialogue (*"yeah sounds good, let's ship Tuesday"*). |

### Decision Thresholds & Behavior

| Score Range | Classification | System Behavior |
|---|---|---|
| `>= 0.75` | **`DirectToMimir`** | Immediately route to `mimir-brain` Action/Deep Tier; surface response or execute safe action; highlight utterance in popover as a Mimir interaction. |
| `0.45 .. 0.75` | **`UncertainAsk`** | **Never execute desktop actions automatically.** Show a subtle, non-focus-stealing suggestion chip in the popover (e.g., *"Search Gmail for 'Panther Lake budget'?" [Yes] [Ignore]*) and update ambient context. |
| `< 0.45` (in meeting, muted) | **`AmbientThought`** | Log utterance as private side-note (never merged as public meeting speech); feed into sliding window for ambient context prefetch & ADHD Reel. |
| `< 0.45` (in meeting, unmuted) or solo | **`MeetingSpeech` / `SoloSpeech`** | Feed into sliding-window batcher (`SPEC-04`) to track conversation flow, update ADHD Reel, and silently prefetch related Obsidian/Workspace docs. |

---

## 6. Data Contracts (`mimir-core`)

```rust
// Conceptual interface contracts (specification only)

pub enum MuteState {
    Muted,
    Unmuted,
    Unknown,
}

pub enum SignalConfidence {
    High,
    Medium,
    Low,
    Unknown,
}

pub struct ActiveMeeting {
    pub session_id: SessionId,
    pub title: String,
    pub attendees: Vec<String>,
    pub meeting_url: Option<String>,
    pub platform: MeetingPlatform, // GoogleMeet, Zoom, SlackHuddle, Unknown
    pub granola_meeting_id: Option<String>,
    pub started_at_ms: i64,
    pub scheduled_end_ms: Option<i64>,
}

pub struct SituationalContext {
    pub mode: ContextMode, // SoloAmbient, MeetingUpcoming, InMeetingUnmuted, InMeetingMuted, MeetingWrapUp
    pub active_meeting: Option<ActiveMeeting>,
    pub mute_state: MuteState,
    pub mute_confidence: SignalConfidence,
    pub mute_source: String, // e.g., "meet-extension", "zoom-ax", "os-input", "none"
    pub granola_active: bool,
    pub updated_at_ms: i64,
}

pub struct AddressingDecision {
    pub utterance_id: UtteranceId,
    pub classification: AddressingClass, // DirectToMimir, UncertainAsk, AmbientThought, MeetingSpeech, SoloSpeech
    pub score: f32,
    pub reasons: Vec<String>,
}
```

### Calendar Meeting-Window Contracts (`mimir-context`, `REQ-CTX-06`)

```rust
// Conceptual interface contracts (specification only)

pub struct CalendarEventInfo {
    pub id: String,
    pub title: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub attendees: Vec<String>,
    pub meeting_url: Option<String>, // Meet / Zoom / Teams conference URL
}

pub enum MeetingWindowState {
    Upcoming { starts_in_ms: i64 }, // start - 10 min <= now < start
    Active { remaining_ms: i64 },   // start <= now < end
}

pub struct CalendarMeetingWindow {
    pub event: CalendarEventInfo,
    pub state: MeetingWindowState,
}

#[async_trait]
pub trait CalendarEventSource: Send + Sync {
    async fn fetch_upcoming_events(&self, now_ms: i64) -> Result<Vec<CalendarEventInfo>>;
}

// CalendarProbe implements ContextProbe (id "google-calendar") and converts the
// correlated window into a PartialContextSignal fused by ContextEngine.
```

---

## 7. Privacy & Transparency Guardrails

- When Mimir enters `InMeetingMuted` (heightened side-channel listening), the menu bar icon visually shifts to its distinct **Muted-Attentive** badge (`SPEC-07`) so you always have ambient confirmation that Mimir knows you are muted.
- If macOS Accessibility permission is not granted, Mimir MUST still function cleanly via Calendar + Granola + Wake Phrase + Hotkey, displaying a non-intrusive status note in Settings explaining which probe is disabled.

---

## 8. Non-Goals (MVP)

- Controlling/toggling Zoom or Google Meet's mute button on the user's behalf (Mimir observes mute state; it never unmutes you!).
- Voiceprint / speaker verification to reject other voices in the room (deferred to Post-MVP; single close-talk mic + mute signal suffices for MVP).
