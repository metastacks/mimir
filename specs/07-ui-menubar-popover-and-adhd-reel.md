---
id: SPEC-07
title: "UI: Menu Bar, Popover HUD & ADHD Context Reel"
status: verified
phase: mvp
depends_on:
  - SPEC-00
  - SPEC-04
  - SPEC-06
crates:
  - mimir-ui
  - mimir-app
  - mimir-platform
acceptance_criteria:
  - AC-023
  - AC-024
  - AC-025
  - AC-026
---

# SPEC-07: UI — Menu Bar, Popover HUD & ADHD Context Reel

## 1. Purpose

Design a **calm, ultra-scannable, low-power user interface** centered around a small macOS menu bar icon and an optional top-right popover / floating HUD panel. While Mimir listens and thinks in the background, you can glance up (or pin the panel open during a call) to watch the live streaming transcript, see how Mimir is organizing and connecting context, interact with pop-up questions/actions, and stay effortlessly grounded via the pinned **ADHD Context Reel** at the bottom.

---

## 2. Requirements

- `REQ-UI-01`: On macOS, Mimir MUST run as a menu bar accessory app (`LSUIElement` / `NSApplicationActivationPolicy::Accessory`) with **no Dock icon** and a minimal crisp template icon in the top-right menu bar.
- `REQ-UI-02`: Clicking the menu bar icon (or pressing the toggle shortcut) MUST open a top-right **Popover HUD** anchored beneath the menu bar icon, supporting both **Auto-Hide** (dismiss on click-outside) and **Pin-On-Top** (stay visible beside Zoom/Meet without stealing focus).
- `REQ-UI-03`: The Popover HUD MUST present three clearly separated zones:
  1. **Top Status & Audio Strip** (mic, live VAD/level visual, meeting/mute/Granola badges, localized build/version strip, collapsible live `⚙` Tuning drawer with two tabs — `Audio & VAD` with live dBFS/VAD readout, presets, sliders, and `Context Window` with sliding-window/batching/episode presets, sliders, `Clear Window`, and Save-to-`config.toml` — controls)
  2. **Middle Live Interpretation & Transcript Stream** (real-time STT, Mimir interpretation annotations, retrieved context cards, direct chat/actions)
  3. **Bottom Pinned Dual-Horizon Context Panel & "ADHD Context Reel"** (always visible, never scrolled out of sight: **🏛 THEME** long-term overarching theme + stability pill + anchor tags, **🧭 NOW** short-term topic, **↩ FROM** prior themes & topics, and **◦ OPEN** loops)
- `REQ-UI-04`: When the Popover HUD is closed/hidden, UI rendering MUST consume **0% GPU and ~0% CPU** (no hidden animation frames or continuous re-renders; core events queue or update lightweight state snapshots only).
- `REQ-UI-05`: `AskUser` pop-up questions (`SPEC-06`) MUST display cleanly whether the popover is open (inline elevated prompt card) or closed (non-focus-stealing top-right floating toast card beneath the menu bar icon).
- `REQ-UI-06`: UI components MUST be authored cleanly in **Dioxus 0.7+** (per `ADR-001`) over `mimir-core`'s typed `UiSnapshot` / `UiEvent` stream so the exact same component hierarchy scales from macOS desktop → Linux tray popover → Android mobile bottom-sheet UI.
- `REQ-UI-07`: Mimir MUST survive macOS sleep/wake cycles and USB microphone hot-plug (e.g. `OBSBOT` unplug/replug): `mimir-platform`'s `SystemPowerAndDeviceMonitor` runs on the existing 2-second coordinator tick, detects sleep/wake via a monotonic-vs-wall-clock gap `> 4_000 ms` (`PowerLifecycleEvent::SystemWoke`) and input device list diffs (`DeviceTopologyChange`), and the audio worker MUST then cleanly re-attach the desired microphone via `DeviceSelector` (pinned → configured fallbacks → system default), publishing `AudioEvent::DeviceAttached` / `AudioEvent::DeviceFallback` / `AudioEvent::DeviceUnavailable` so the HUD and menu bar reflect the recovered input.
- `REQ-UI-08`: Mimir MUST support macOS login-item startup via LaunchAgent: `mimir --install-login-item` writes `~/Library/LaunchAgents/io.mimir.app.plist` (`ProgramArguments = [<mimir binary>, --background]`, `RunAtLoad = true`, `KeepAlive = false`) using plain `std::fs` file I/O with zero shell / `launchctl` spawns, `mimir --uninstall-login-item` removes it, and `mimir --background` launches with the Popover HUD closed (overriding `ui.start_pinned`) so login startup stays quietly in the menu bar.
- `REQ-UI-09` *(v1.1 — Option D Timeline Rail & Paragraph Coalescing, `ADR-010`)*: Zone 2 MUST replace segregated bucket loops and IM chat bubbles with a single unified chronological **Timeline Rail** (`40 px` monospace timestamp gutter + `2 px` vertical left rail color-coded by mode: `In Meeting`, `Muted Aside`, `To Mimir`, `Skill`, `Ambient`) containing ordered `TimelineBlock` entries. Consecutive same-mode utterances separated by `< 4.0 s` (with no topic shift) MUST coalesce into the same living block rather than spawning fragmented cards; when a new statement begins (mode change, topic shift, or pause `>= 4.0 s`), the settled entry remains on the rail and the timeline advances downward and repeats.
- `REQ-UI-10` *(v1.1 — Top Tinted Running-Summary Inset & Soft De-Blur Refinement, `ADR-010`)*: Every `TimelineBlock` MUST display an obvious **Tinted Inset** callout (`rounded-lg`, mode-tinted border + subtle surface fill, `✦ Refining…` / `✦ Updated` / `✦ Summary` badge) positioned directly at the **top of that entry above its full live transcription**. Beneath the inset, `HudStateModel` MUST reconcile `confirmed_prefix` and `volatile_tail` (`SPEC-02` `REQ-STT-05`) via word-level diffing (`LCP` + `LCS`) so unchanged words remain pixel-locked while newly spoken and revised tokens animate with **Soft De-Blur** (`opacity` + gentle `blur(3 px) -> 0` entrance and `blur(2 px) -> 0` + brief primary tint on revised tokens; automatic opacity-only fallback under `prefers-reduced-motion`), respecting `<= 20 Hz` coalesced frame updates and `0%` hidden GPU (`AC-026`).
- `REQ-UI-11` *(v1.1 — Chronological Inline Attachments & Streaming Replies)*: Context chips (`ContextItemsSurfaced`), skill ribbons (`SkillCompleted`), guard redaction notices (`[REDACTED:*]` inline pills), and progressive `BrainEvent::AssistantStreamDelta` responses MUST anchor chronologically inside or directly beneath their originating `TimelineBlock` rather than collecting in out-of-order top/bottom buckets.
- `REQ-UI-12` *(v1.1 — Smart Auto-Scroll & Keyboard Input Ergonomics)*: Zone 2 MUST auto-scroll smoothly while anchored at the live edge, pause auto-scroll with a subtle `↓ Jump to live` control whenever the user manually scrolls upward, and submit `UiCommand::SubmitTextPrompt` when pressing `Enter` in the fallback text input field.
- `REQ-PLT-01` *(v1.1 — Zero-Polling OS Event Listeners)*: `mimir-platform` MUST expose an interrupt-driven `PlatformEventStream` (`tokio::sync::mpsc::Receiver<SystemMonitorEvent>`) backed on macOS by native CoreAudio `AudioObjectAddPropertyListener` callbacks (`kAudioHardwarePropertyDevices`, `kAudioHardwarePropertyDefaultInputDevice`) and macOS sleep/wake notifications (`IORegisterForSystemPower` / `NSWorkspace`), eliminating the 2-second hardware/power polling ticker during silence (`0` idle timer wakeups/sec).
- `REQ-PLT-02` *(v1.1 — Split `mimird` LaunchAgent & Ephemeral HUD Lifecycle)*: `LaunchAgentManager` MUST target the headless E-core `mimird` daemon (`QOS_CLASS_UTILITY` via `pthread_set_qos_class_self_np`) while the minimal tray stub (`< 8 MB`) spawns and detaches the ephemeral Dioxus `WKWebView` HUD process on demand so zero WebKit helper processes remain resident when the HUD is closed (`AC-058`, `AC-059`).

---

## 3. Toolkit & Native Window Architecture (`ADR-001`)

| Layer | Crate / Technology | Responsibility |
|---|---|---|
| **Menu Bar / System Tray** | `dioxus::desktop::trayicon` (`tray-icon` 0.21) + `dioxus::desktop::muda` (`muda` 0.17) + `use_global_shortcut` | macOS `NSStatusItem` 32×32 RGBA state-badged icon + compact localized running-build label (`v<semver>+<build> · <local date/time>` via `tray.set_title` and full git/build info in the tray tooltip & top disabled dropdown item), left-click native menu (Build Info, Toggle HUD, Pause/Resume Mic, Mini ADHD Reel, Quit), `Alt+Space` push-to-talk, and Linux `StatusNotifierItem` support. |
| **Popover Window Behavior (macOS)** | `mimir-platform` (`objc2` thin `NSPanel` shim) | Sets `NSApplicationActivationPolicy::Accessory`, configures floating `NSPanel` with `NonactivatingPanel` mask so pinning during a meeting never steals focus, anchors top-right beneath `tray-icon` rect, supports native frosted glass vibrancy (`NSVisualEffectView`), and works across macOS Spaces / full-screen calls. |
| **UI Components & Layout** | **Dioxus 0.7+** (`dioxus-desktop` MVP; compatible with `dioxus-native` Blitz & `dioxus-mobile` Android) | Reactive Rust RSX components for transcript stream, context cards, interactive prompt boxes, settings drawer, and the bottom ADHD Context Reel — leveraging your existing Dioxus experience from `billpay`. |
| **Audio & Event Graphics** | Lightweight inline SVG / Canvas sparkline driven by event-batched telemetry (`<= 15–20 Hz` only while visible) | Smooth real-time microphone RMS waveform bars + subtle VAD pulse + batching activity indicator without spinning a 60–120 fps game loop. |

> **Alternative Note (`egui`)**: If during review you prefer a 100% WebView-free immediate-mode UI matching your `airjedi` (`egui`) stack right away, `mimir-ui` can swap Dioxus for `egui/eframe` without modifying a single trait in `mimir-core`, because all UI state flows through `UiStateSnapshot` + `UiCommand`.

---

## 4. Menu Bar Icon State Machine

The menu bar icon uses crisp monochrome macOS template glyphs (auto-adapting to Light/Dark menu bars) with a single tiny semantic accent dot only when heightened attention is active:

| State | Icon Visual | Tooltip / Right-Click Status |
|---|---|---|
| `IdleListening` | Minimal Mimir rune / ear-wave glyph (calm outline) | `Mimir: Listening (MacBook Pro Mic)` |
| `ActiveSpeech` | Subtle animated 2-state wave pulse (throttled 2 Hz) | `Mimir: Hearing speech...` |
| `InMeetingUnmuted` | Glyph + hollow meeting ring | `Mimir: In Meeting (Unmuted · Granola Active)` |
| `InMeetingMuted` | Glyph + **solid amber/teal attention dot** | `Mimir: Meeting Muted — Listening for You` |
| `ThinkingOrAction` | Subtle rotating/breathing ring | `Mimir: Searching Obsidian & Drive...` |
| `PromptWaiting` | Glyph + notification badge dot | `Mimir: Question waiting (click to view)` |
| `PausedPrivacy` | Slash-through glyph (dimmed) | `Mimir: Paused (Microphone Off)` |
| `MicError` | Glyph + warning indicator | `Mimir: Pinned Mic Disconnected` |

---

## 5. Popover HUD Layout & Wireframe

Default dimensions: **`400 px` wide × `620 px` tall** (user-resizable width `360–560 px`, height `480–820 px`), anchored in the top-right directly beneath the menu bar icon.

```text
┌──────────────────────────────────────────────────────────┐
│ ● Mimir   [Meet · MUTED]  [Granola ✓]    [Pin] [⏸] [⚙] │  <- Zone 1: Status & Controls
│ v1.1.0+76 · Dec 9, 2026 8:35 PM              rev 9e09891 │     (Localized build date/time & version)
│ 🎙 Studio USB  ▁▃▆█▅▂▁  Listening · Batch idle           │     (Throttled 15 Hz RMS/VAD bar)
├──────────────────────────────────────────────────────────┤
│ [All]  [Transcript]  [Context (3)]  [Skills]             │  <- Filter Tabs (optional focus)
│                                                          │
│ 10:14  YOU (Meeting)                                     │  <- Zone 2: Live Interpretation
│   "Let's make sure the Panther Lake timeline aligns      │     & Transcript Stream
│    with Q3 hardware enablement."                         │     (Scrollable; auto-scrolls
│                                                          │      unless user scrolls up)
│   ✦ Mimir noticed: Topic -> Intel Panther Lake Q3        │
│     Fetched via google-workspace · Obsidian · slmrs:     │
│     ┌──────────────────────────────────────────────────┐ │
│     │ 📝 Obsidian · Panther Lake QBR Notes (2d ago)  ↗ │ │
│     │ ✉  Gmail · Re: Panther Lake Server Rack (3d)   ↗ │ │
│     │ 📊 Sheets · H1/Q3 Enablement Matrix            ↗ │ │
│     └──────────────────────────────────────────────────┘ │
│                                                          │
│ 10:15  YOU (Muted → Mimir)                               │
│   "Mimir, show me Intel Panther Lake NPU TOPS specs."    │
│                                                          │
│   ⚡ SKILL · show-me-web-search                          │  <- High-level recognized skill
│     Opened Google Search: "Intel Panther Lake NPU TOPS"  │     invocation surfaced clearly
│     [✓ Opened in Browser]  [Summarize in Mimir]          │
│                                                          │
│ 10:16  YOU (Live partial...)                             │
│   "Wait, did Preston confirm when the test server..."▌   │  <- Live streaming partial text
│                                                          │
│ ┌──────────────────────────────────────────────────────┐ │
│ │ Type or ask Mimir anything...                 [Send] │ │  <- Quiet text input fallback
│ └──────────────────────────────────────────────────────┘ │
╞══════════════════════════════════════════════════════════╡
│ 🧭 RIGHT NOW  ·  Aligning Intel Panther Lake Q3 dates    │  <- Zone 3: Pinned Bottom
│ ↩  CAME FROM  ·  Wrapped ROSCon report & demo logistics  │     "ADHD Context Reel"
│ ◦  OPEN LOOP  ·  Confirm Oct 5 dry-run · Server ETA      │     (Always visible, high-
│                                       [Meet · Muted · 3] │      contrast, anti-flicker)
└──────────────────────────────────────────────────────────┘
```

### 5.1 `v1.1` Zone 2 Specification — Option D Timeline Rail + Tinted Running-Summary Inset (`ADR-010`)

In `v1.1` (`REQ-UI-09`–`REQ-UI-12`), Zone 2 eliminates IM chat bubbles and out-of-order sections in favor of a continuous **Timeline Rail** where every spoken block leads with an obvious **Tinted Inset** running summary right above its live transcription:

```text
  10:14  ● In Meeting  (2px emerald left rail; settled blocks gently recede to 0.80 opacity)
         │ ┌────────────────────────────────────────────────────┐
         │ │ ✦ SUMMARY                                  settled │  <- Tinted Inset at TOP
         │ │ Align Panther Lake QBR with Q3 enablement; check   │     of this transcription
         │ │ Preston's ETA on the test server rack.             │
         │ └────────────────────────────────────────────────────┘
         │ Let's make sure the Panther Lake QBR timeline aligns   <- Full settled transcript
         │ with Q3 hardware enablement. Wait, did Preston confirm    right beneath inset
         │ when the test server rack arrives?
         │ [📝 Obsidian · Panther Lake QBR Notes ↗] [✉ Gmail ↗]   <- Inline block-anchored chips
         │
  10:16  ● Muted Aside · listening…  (2px amber left rail with subtle breathing pulse)
         │ ┌────────────────────────────────────────────────────┐
         │ │ ✦ REFINING…                                   live │  <- Updates progressively as
         │ │ Revised: Move dry run from Tuesday → Oct 5 (rack). │     speaker self-corrects
         │ └────────────────────────────────────────────────────┘
         │ Let's keep the dry run on Tuesday afternoon—actually   <- Confirmed prefix (solid)
         │ no, push it to October fifth instead so the rack...▌      + volatile tail (soft de-blur)
```

- **Refinement Motion (`Soft De-Blur`)**:
  - Confirmed prefix tokens remain pixel-locked in place (`opacity: 0.90`, `filter: none`).
  - Newly arriving volatile tokens fade and de-blur softly (`opacity: 0 -> 0.60`, `filter: blur(3px) -> 0`, `260 ms` `cubic-bezier(0.22, 1, 0.36, 1)`).
  - Phonetic or semantic token revisions apply a targeted Soft De-Blur + brief subtle tint (`260–600 ms`) *only* to modified word spans while the top Tinted Inset cross-fades cleanly (`340 ms` ease-out).
  - Under `@media (prefers-reduced-motion: reduce)`, blur and pulse animations disable automatically in favor of minimal `120 ms` opacity transitions.

---

## 6. Deep Dive: Bottom "ADHD Context Reel" UX Specification

The **ADHD Context Reel** is pinned permanently to the bottom of the HUD (never scrolls away) and is intentionally designed with low visual noise so someone returning focus after a 30-second distraction can re-orient in **one glance**:

1. **Three Fixed Lines (Maximum)**:
   - **RIGHT NOW**: Bold primary line — exact current conversation/work focus (`<= 14 words`).
   - **CAME FROM**: Muted secondary line — the immediate prior topic or transition breadcrumb (`<= 14 words`).
   - **OPEN LOOP**: 1–2 ultra-short cues (active question, decision needed, or top relevant document).
2. **Visual Stability (Anti-Flicker)**:
   - Cross-fade gently (`250 ms` ease) only when `AdhdContextReel.revision` increments.
   - Never jumps height or shifts layout while you read (fixed compact card container).
3. **One-Click Grounding**:
   - Clicking **CAME FROM** expands a tiny inline popover showing the last 5 topic breadcrumbs of the session (with timestamps).
   - Clicking an **OPEN LOOP** document reference opens it or scrolls the middle stream to its context card.
4. **Mini-Mode (Optional Compact HUD)**:
   - A collapse button in the header can shrink the entire pinned HUD down to **just the Status Strip + ADHD Context Reel** (`400 × 135 px` floating card in the top-right corner) for distraction-free monitoring during intense meetings!

---

## 7. Pop-Up Question / Action Prompt Box UX

When `mimir-actions` emits `ActionRequest::AskUser`:
- **If Popover is Open**: Renders as a high-contrast elevated card directly above the ADHD Context Reel with clear action buttons (`[1] ...`, `[2] ...`, `[Dismiss]`) and optional text reply.
- **If Popover is Closed**: Opens a sleek, small **non-focus-stealing floating card** (`360 px` wide, auto-height) directly beneath the top-right menu bar icon:
  ```text
  ┌────────────────────────────────────────────────┐
  │ 🤖 Mimir noticed (while muted)             [×] │
  │ Open "H1/Q3 Enablement Matrix" in Sheets?      │
  │ [Open Sheet]   [Show Summary]   [Not now]      │
  └────────────────────────────────────────────────┘
  ```
- Auto-dismisses gracefully after `timeout_secs` (default `30 s` for ambient suggestions) so stale prompts never linger on screen.

---

## 8. Event-Driven Graphics & Batching to the UI Thread

To keep the UI buttery-smooth AND energy-efficient:
1. **UI Visibility Gate**: `mimir-ui` sends `UiCommand::SetVisibility { open: bool, mini_mode: bool }` to `mimir-core`.
   - When `open == false`: `mimir-audio` suppresses `AudioEvent::Telemetry` completely; `mimir-ui` pauses all animations and frame ticks; only tray-icon state transitions and `AskUser` toasts wake the UI thread.
2. **Coalesced UI Frame Updates**: When `open == true`, rapid `TranscriptEvent::Partial` and `AudioEvent::Telemetry` events are coalesced into a bounded channel at **max 15–20 updates/sec** (50–66 ms batches), eliminating redundant VDOM diffs.
3. **Screen-Share Safe Toggle**: One-click eye icon in the header instantly blurs/hides email and note body excerpts while keeping the live transcript and ADHD Reel titles clean during screen sharing.
4. **Live Microphone Selector & Interactive Test Bench (`🧪`)**: Zone 1 provides an inline `<select>` microphone switcher when multiple inputs are attached, plus a collapsible `🧪` Test Bench bar (`Sim: Meet Muted`, `Sim: Meet Live`, `Sim: End Call`, `Sim: PIN Guard`, `Sim: Show-Me Search`) and `mimir --open` / `mimir --doctor` / `mimir --background` CLI flags for rapid interactive testing without waiting for a scheduled call (login-item flags in §9).

---

## 9. Sleep/Wake Recovery, Mic Hot-Plug & Login Item

Mimir runs continuously for weeks on a laptop that sleeps, wakes, docks, and re-plugs USB microphones (e.g. an `OBSBOT` Meet camera). Two `mimir-platform` mechanisms keep the menu bar daemon healthy across those transitions with zero user interaction (`REQ-UI-07`):

1. **`SystemPowerAndDeviceMonitor`** runs inside the existing 2-second coordinator tick and performs two cheap checks per tick:
   - **Sleep/wake detection**: compares elapsed *wall-clock* time against elapsed *monotonic* time since the previous tick. Monotonic clocks (`mach_absolute_time` on macOS, `CLOCK_MONOTONIC` on Linux) freeze while the system is asleep, so a gap of `> 4_000 ms` between the two deltas means the system slept and woke → `PowerLifecycleEvent::SystemWoke`. Scheduler jitter and small NTP corrections stay far below the threshold.
   - **Input topology tracking**: diffs the hardware input device UID list (`mimir-audio` / `cpal` enumeration) between ticks → `DeviceTopologyChange { added_uids, removed_uids }`.
2. **Audio re-attachment**: either event bumps a lock-free signal to the audio worker, which re-runs the `DeviceSelector` policy (pinned mic → configured fallbacks → system default), rebuilds the `cpal` capture stream, and publishes `AudioEvent::DeviceAttached` / `AudioEvent::DeviceFallback` / `AudioEvent::DeviceUnavailable` so the HUD status strip and menu bar icon reflect the recovered input. A system wake forces a full stream rebuild even when the device list is unchanged, because CoreAudio streams can come back silent after a sleep transition. The logic is fully covered by portable unit tests that run identically on Linux and macOS.

### Login Item (macOS LaunchAgent, `REQ-UI-08`)

| CLI Flag | Effect |
|---|---|
| `mimir --install-login-item` | Writes `~/Library/LaunchAgents/io.mimir.app.plist` via plain `std::fs` (zero `launchctl` / shell spawns): `Label = io.mimir.app`, `ProgramArguments = [<mimir binary>, --background]`, `RunAtLoad = true`, `KeepAlive = false`. `launchd` scans the per-user `LaunchAgents` directory at login and starts Mimir automatically. |
| `mimir --uninstall-login-item` | Removes the plist; reports whether one was installed. |
| `mimir --background` | Starts with the Popover HUD closed (overrides `ui.start_pinned = true`) so LaunchAgent login startup stays quietly in the menu bar without popping the HUD. |

`KeepAlive = false` is deliberate: quitting Mimir from the tray menu actually stops it, and only a macOS login (or an explicit `mimir` launch) starts it again — Mimir never fights the user for survival.

> **Post-MVP `v1.1` Split Daemon & Event-Driven Lifecycle (`SPEC-08` §5)**: Splits the single-process MVP binary into a headless `< 20 MB` `mimird` daemon (`mimir.sock` Unix-socket IPC) plus an ephemeral attachable HUD client (terminating `WKWebView` helper processes completely when closed) and replaces the 2-second poll tick with native CoreAudio `AudioObjectAddPropertyListenerBlock` and IOKit sleep/wake notifications (`0` idle timer wakeups/sec).

---

## 10. Cross-Platform Adaptation (Linux & Android)

| Platform | Tray / Launch Surface | HUD Layout (Same Dioxus Components) |
|---|---|---|
| **macOS (MVP)** | `NSStatusItem` (`tray-icon`) + `NSPanel` top-right popover / pinned floating HUD | 3-zone vertical popover (`400 × 620`) + optional Mini ADHD Reel bar |
| **Linux (Post-MVP)** | `StatusNotifierItem` (`tray-icon`) + floating frameless Wayland/X11 popup (`layer-shell` or floating window) | Same 3-zone vertical popover |
| **Android (Post-MVP)** | Persistent notification (Foreground Service showing `RIGHT NOW` in notification text!) + full-screen / split-screen Dioxus Mobile view | Same 3-zone components stacked vertically with bottom-pinned ADHD Context Reel above mobile input bar |

---

## 11. Non-Goals (MVP)

- Full-screen multi-pane knowledge-base editor or calendar manager (Mimir is a lightweight ambient HUD that *links into* Obsidian, Browser, and Granola rather than replacing them).
- Custom 3D visualizations or heavy always-running 60+ fps animations.
