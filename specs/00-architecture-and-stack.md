---
id: SPEC-00
title: Architecture, Workspace & Toolkit Stack
status: verified
phase: mvp
depends_on: []
crates:
  - mimir-core
  - mimir-ipc
  - mimir-daemon
  - mimir-app
---

# SPEC-00: Architecture, Workspace & Toolkit Stack

## 1. Purpose & Design Philosophy

Mimir is designed to run silently all day on a **MacBook Pro (Apple Silicon)** with negligible battery and thermal impact, while preserving clean portability to **Linux** and **Android**. To achieve both native Apple Silicon polish and cross-platform longevity, Mimir follows four core engineering principles:

1. **Pure-Rust Portable Core (`mimir-core`)**: Audio orchestration, VAD, STT/TTS abstractions, sliding-window state, event batching, storage, MCP/API connectors, and agent policy live in OS-agnostic Rust crates with zero UI or AppKit dependencies.
2. **Thin Platform & UI Adapters**: macOS-specific behaviors (CoreAudio device metadata, `LSUIElement` menu bar accessory mode, `NSPanel` popover anchoring, Accessibility/AppleScript meeting & mute probes) sit strictly behind traits in `mimir-platform`, making Linux (`PipeWire`, `D-Bus`/`StatusNotifierItem`, `xdg-open`) and Android (`AAudio`, Foreground Service, Android Intents, Compose or Dioxus Mobile) straightforward future adapters.
3. **Event-Driven, Zero-Idle-Spin Pipeline**: Every subsystem communicates over bounded Tokio/crossbeam typed event channels. When you are silent and the popover is closed, no GPU frames render, no STT model runs, and no LLM tokens are consumed.
4. **Build on Proven Rust Precedents**: Rather than reinventing audio codecs, ONNX runtimes, or MCP protocols, Mimir builds directly on mature 2025–2026 Rust crates validated by production local-first audio/meeting apps.

---

## 2. Requirements

- `REQ-ARCH-01`: All business logic, audio orchestration, storage, and AI pipeline state MUST compile without macOS-only frameworks so the workspace builds cleanly on `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, and `aarch64-linux-android` (core crates).
- `REQ-ARCH-02`: The UI layer MUST communicate with the backend exclusively through a typed command/event bus (`UiCommand` → Core, Core → `UiEvent` / `UiSnapshot`), enabling the popover UI, future Android UI, headless CLI, and automated harness to share identical semantics.
- `REQ-ARCH-03`: The core runtime MUST be operable headlessly (without a window system or microphone hardware) for deterministic replay testing and agentic harness verification.
- `REQ-ARCH-04`: Local persistence MUST use an embedded, zero-daemon database (SQLite via `rusqlite` / `sqlx` with WAL mode and FTS5) plus local compressed audio files on disk.
- `REQ-ARCH-05`: Native desktop GUI toolkits (`dioxus-desktop`, `tray-icon`, `muda`) MUST be feature-gated behind `mimir-ui/desktop-shell` (enabled automatically on `target_os = "macos"` by `mimir-app`) so the full workspace compiles and runs headlessly in Linux CI and WOPR OpenShell sandboxes without GTK/WebKit display dependencies, while shipping a Developer ID signed `Mimir.app` bundle (`macos/Makefile`, `macos/scripts/build-app.sh`) on macOS Apple Silicon. Since `v1.1` the bundle carries two executables — `Contents/MacOS/mimir` (ephemeral tray/HUD client) and `Contents/MacOS/mimird` (always-on headless daemon) — and `make -C macos install` restarts both so upgrades take effect on the next launch.
- `REQ-IPC-01` *(v1.1 — `ADR-009`)*: Mimir MUST split its runtime into a headless, zero-AppKit/zero-WebKit background daemon (`mimird`, `< 20 MB` idle RSS, E-core `QOS_CLASS_UTILITY`) and an ephemeral attachable tray/HUD/CLI client (`mimir`) communicating via length-prefixed JSON frames of `UiSnapshot`, `MimirEvent`, and `UiCommand` over a `0600` owner-only Unix domain socket (`~/Library/Application Support/ai.mimir.app/mimir.sock`) implemented in a portable `mimir-ipc` crate.
- `REQ-IPC-02` *(v1.1 — `ADR-009`)*: `mimir-ipc`'s `IpcClientBridge` MUST expose the same `mimir_core::EventBus` subscription/command semantics to `mimir-ui` (hydrating immediately from `UiSnapshot` on attach, gating live telemetry strictly on active attached client count `client_count > 0`, and handling stale-socket cleanup + reconnect backoff), so `mimir-ui` remains completely transport-agnostic.

---

## 3. High-Level System Architecture

```mermaid
flowchart LR
    subgraph Input["Audio & Signal Layer"]
        MIC["Designated Mic<br/>(cpal / CoreAudio)"] --> VAD["Silero VAD<br/>(INT8 / E-Core)"]
        VAD --> REC["Opus Disk Archiver<br/>(mimir-audio)"]
        VAD --> STT["Streaming + Final STT<br/>(mimir-stt)"]
        OS["OS / Browser / Zoom<br/>Mute & Meeting Probes"] --> CTX["Context Fusion<br/>(mimir-context)"]
        CAL["Calendar & Granola<br/>MCP / API"] --> CTX
    end

    subgraph Core["Mimir Core Engine (Event-Driven Rust)"]
        STT -->|"raw str"| GUARD["Secret & PIN Guard<br/>(mimir-guard, <100µs)"]
        GUARD -->|"GuardedText"| BUS(("Typed Event Bus<br/>(tokio broadcast/mpsc)"))
        CTX --> BUS
        BUS --> BRAIN["Sliding-Window Brain<br/>& Event Batcher<br/>(mimir-brain)"]
        BRAIN <--> SKILLS["Verbal Skills &<br/>Specialized Sub-Agents<br/>(mimir-skills)"]
        BRAIN <--> STORE[("Local SQLite + FTS5<br/>+ Audio Segments")]
        SKILLS <--> CONN["Plugin & Connector Layer<br/>google-workspace crate (in-proc)<br/>MCP (Granola, slmrs) · Obsidian"]
        BRAIN <--> CONN
        SKILLS --> ACT["Action Executor<br/>Open URL / Google Search<br/>Open File · Ask User"]
        BRAIN --> ACT
    end

    subgraph Presentation["UI & Platform Shell"]
        BUS --> UI["Menu Bar Icon<br/>+ Top-Right Popover HUD<br/>+ Bottom ADHD Context Reel"]
        ACT --> UI
        UI -- "UiCommand" --> BUS
    end
```

---

## 4. Cargo Workspace Crate Topology

The repository will be organized as a Cargo workspace with strict unidirectional dependency boundaries:

```text
mimir/
├── specs/                        # Authoritative specs & manifest.yaml (agent-harness source of truth)
├── fixtures/                     # Deterministic audio clips & 5 YAML scenario replays
├── skills/                       # Bundled SKILL.md definitions (show-me-web-search, remember-note, etc.)
├── plugins/                      # Declarative plugin.toml descriptors (Granola, Obsidian, slmrs)
├── scripts/                      # Canonical cross-platform gate (`wopr-verify.sh`)
├── macos/                        # Native Apple Silicon Mimir.app bundler, icon pipeline & Developer ID signing
└── crates/
    ├── mimir-core/               # Shared domain types, EventBus, config, SQLite schema (incl. episodes), traits
    ├── mimir-audio/              # cpal capture, StreamingResampler, SileroHybridVad, Opus archiver
    ├── mimir-guard/              # <100µs post-STT password/PIN/API-key scrubber producing GuardedText
    ├── mimir-stt/                # SttEngine & SttModelRegistry, lazy Whisper Metal unload, Parakeet TDT v3
    ├── mimir-context/            # Meeting state machine, CalendarMeetingWindow probe, mute & addressing fusion
    ├── mimir-brain/              # Sliding-window state, Gemini/Ollama JSON providers, fallback router, episodes
    ├── mimir-skills/             # Claude-style SKILL.md registry, parallel scout fan-out, guarded remember-note
    ├── mimir-connectors/         # Live in-proc GWS OAuth2/Calendar/Drive/Gmail + MCP Streamable HTTP/SSE + FTS5
    ├── mimir-actions/            # Permissioned action runner: open browser/search, open file, prompt box
    ├── mimir-platform/           # OS adapters: macos (NSPanel, zero-poll CoreAudio/IOKit listeners, LaunchAgent)
    ├── mimir-ipc/                # (v1.1) Portable 0600 Unix-socket daemon host & EventBus client bridge
    ├── mimir-daemon/             # (v1.1) Headless zero-UI mimird daemon: Stage-0..3 cascade, platform events, IPC host
    ├── mimir-ui/                 # HudStateModel (portable) + desktop-shell feature (Dioxus Timeline Rail HUD + tray)
    ├── mimir-app/                # Thin client binary wiring workspace crates (mimir tray/HUD client attaching via IPC)
    ├── mimir-harness/            # 5-gate spec traceability, DAG, scenario replay, security & perf verifier
    └── mimir-eval/               # (v1.1) Public speech/ESC-50 4-pillar baseline & regression benchmark CLI
```

### Boundary Invariants (Enforced by Harness)
- `mimir-core` MUST NOT depend on any other `mimir-*` crate, GUI crate, or OS-specific crate.
- `mimir-audio`, `mimir-guard`, `mimir-stt`, `mimir-context`, `mimir-brain`, `mimir-skills`, `mimir-connectors`, and `mimir-actions` depend ONLY on `mimir-core` (with `mimir-stt` calling `mimir-guard` to construct `GuardedText`, and `mimir-skills` coordinating trait-defined connectors/actions via `mimir-core` contracts; none depend on `mimir-ui` or concrete `mimir-platform` implementations).
- `mimir-ui` depends ONLY on `mimir-core` (and UI toolkits); it never touches SQLite, microphones, or HTTP APIs directly.
- All external I/O (mic, LLM, MCP, Google APIs, OS probes, action execution) is hidden behind async Rust traits so `mimir-harness` can inject deterministic mocks.

---

## 5. Reusable Open-Source Rust Precedents Evaluated

Before selecting crates, we evaluated existing high-performance Rust audio/meeting projects to avoid reinventing solved primitives:

| Project / Crate | What It Proves / Provides | How Mimir Reuses or Adapts It |
|---|---|---|
| **`transcribe-rs`** (used by *Handy*) | Unified Rust `SpeechModel` trait across ONNX (`Parakeet TDT v3`, `Moonshine`, `SenseVoice`) via `ort` + CoreML and GGML (`whisper.cpp`) via Metal/CoreML. | **Direct dependency candidate** for `mimir-stt` finalized utterance transcription on Apple Silicon, Linux, and Android. |
| **`sherpa-onnx` / `sherpa-rs`** | Production on-device streaming Zipformer STT, Silero VAD, keyword spotting ("Mimir"), and speaker diarization via ONNX Runtime. | **Direct dependency candidate** for ultra-low-latency partial streaming captions and optional local wake-word spotting. |
| **`screenpipe` / `audiopipe`** | Always-on Rust audio capture + local SQLite indexing + MCP exposure on Apple Silicon with low battery overhead. | **Architectural precedent & optional crate**: validates VAD-first chunking, CoreAudio resilience, and exposing live context over MCP. |
| **`hyprnote`** | Open-source local-first Rust meeting assistant on macOS without joining calls as a bot. | **Architectural precedent**: validates calendar-linked local meeting sessions and Markdown-friendly outputs alongside Granola. |
| **`google-workspace`** (core library crate from `googleworkspace/cli`) | Official Rust workspace powering `gws`: dynamic Google Discovery API fetching/caching, validation, retry HTTP client, and `~/.config/gws*` credential layout. | **Direct in-process crate dependency** in `mimir-connectors` — gives full Google Calendar, Gmail, Drive, Docs, and Sheets access in native Rust with **zero shell/CLI subprocesses**. |
| **`rmcp`** (Official Rust MCP SDK) | Official Rust client/server for Model Context Protocol with Streamable HTTP + OAuth/SSE and stdio transports. | **Direct dependency**: powers declarative MCP plugin descriptors for **Granola** (`https://mcp.granola.ai/mcp`), **`slmrs`** (`slmrs mcp`), and future MCP tools. |
| **`cpal` + `ringbuf` + `rubato` + `ogg`/`opus`** | Battle-tested cross-platform Rust audio capture (CoreAudio / PipeWire / AAudio), lock-free audio callback buffering, resampling, and compact speech archiving. | **Direct dependencies** in `mimir-audio`. |
| **`tray-icon` + `muda`** | Standard Rust system tray (`NSStatusItem` on macOS, `StatusNotifierItem` on Linux) and native context menu crates. | **Direct dependencies** in `mimir-ui` / `mimir-platform`. |

---

## 6. Architecture Decision Records (Locked Decisions)

### ADR-001: UI & Graphics Toolkit Selection — `Accepted`

You have already used both **Dioxus 0.7+** (in `billpay`) and **egui** (in `airjedi`) in Rust, and Mimir needs:
- A native macOS menu bar icon + top-right floating popover (`NSPanel` behavior, hidden Dock icon)
- Clean, readable live transcript + rich context cards + clickable links + interactive prompt boxes + bottom **ADHD Context Reel**
- Lightweight audio/activity visualizer graphics
- Future **Linux** and **Android** portability from the same Rust codebase

| Option | Strengths | Trade-offs | Multi-Platform (macOS / Linux / Android) |
|---|---|---|---|
| **A. Dioxus 0.7+ (`dioxus-desktop` MVP → `dioxus-native`/Blitz option) + `tray-icon` *(Selected)*** | Already familiar from your `billpay` stack; reactive Rust RSX components; superb typography, cards, markdown, and frosted-glass popover styling; native `tray-icon`/`muda` hooks; first-class Android target (`dx`); Blitz WGPU renderer removes webview overhead as it matures. | MVP desktop uses lightweight OS native WKWebView (tiny binary, ~30–60 MB RAM while open; can unload/suspend rendering when popover is hidden). Requires thin `objc2` helper for true macOS `NSPanel` non-activating popover polish. | **Excellent** (macOS, Linux, Android officially supported) |
| **B. `egui` / `eframe` + `tray-icon`** | Already familiar from `airjedi`; 100% pure Rust, zero webview, instant audio waveform/timeline plotting, tiny RAM footprint. | Immediate-mode layout makes rich scrollable chat cards, text selection, native macOS vibrancy, accessibility, and mobile touch UX noticeably more work to polish. | **Good** (macOS, Linux, Android via `eframe`, desktop-tool aesthetic) |
| **C. `Slint` + `tray-icon`** | Lightweight native GPU/software rendering, excellent macOS + Linux + Android support, low RAM. | Introduces a new `.slint` DSL you aren't already using; GPL/Royalty-free dual-licensing considerations to verify for future plans. | **Excellent** |
| **D. `GPUI` + `tray-icon`** | Blazing-fast pure-Rust macOS/Linux GPU rendering (Zed's engine). | No Android target; younger standalone crate API churn. | **Desktop only** (macOS, Linux) |

**Decision (`ADR-001`)**: Use **Dioxus 0.7+** (`dioxus-desktop` for macOS MVP with strict zero-render-when-hidden suspension, keeping components clean for `dioxus-native`/Blitz and `dioxus-mobile` Android) paired with **`tray-icon` + `muda`** and a small macOS `objc2` `NSPanel` positioning shim inside `mimir-platform`.

---

### ADR-002 through ADR-007 Summary (All `Accepted`)

- **ADR-002 (STT Engine — `SPEC-02`)**: Two-stage local Apple Silicon pipeline via `sherpa-onnx` streaming partials + `transcribe-rs` (`Parakeet TDT v3 INT8` CoreML/ANE or `Whisper` Metal/CoreML), behind a swappable `SttEngine` trait.
- **ADR-003 (Audio Archiving — `SPEC-01`)**: VAD-gated 16 kHz mono Opus/Ogg segments with a 3-second pre-roll ring buffer (~9 MB/hr of speech, 0 B/s during silence) and rolling 14-day retention.
- **ADR-004 (AI Brain Routing — `SPEC-04`)**: Provider-agnostic tiered `LlmRouter` (fast/local Tier 1 for continuous sliding-window triage, skill matching & ADHD Reel; frontier Tier 2 for direct queries & scoped skill sub-agents).
- **ADR-005 (Direct Addressing & Mute Fusion — `SPEC-03`)**: Layered confidence fusion combining Google Meet mute status + wake phrase (`"Mimir..."`) + verbal skill triggers + pragmatic intent + fallback hotkey.
- **ADR-006 (In-Process `google-workspace` Crate & Declarative Plugin Descriptors — `SPEC-05`, `SPEC-10`)**:
  - **Google Workspace (`1`)**: Embed the **`google-workspace`** Rust crate (from `googleworkspace/cli`) directly in-process (zero shell commands!), reusing `~/.config/gws*` multi-account config and OS keyring.
  - **Granola (`2`), Obsidian (`3`), and `slmrs` (`5`)**: Integrate via declarative **Plugin Descriptors (`plugin.toml`)** supporting MCP (`rmcp` for Granola Streamable HTTP and `slmrs mcp`) and structured argv-safe CLI/local vault access (`obsidian-cli` + local FTS5 index; `slmrs --json` fallback).
  - **MVP Meeting Scope**: Focus macOS MVP meeting detection on **Google Meet (Chrome / Brave / Arc) + Google Calendar + Granola**; defer Zoom desktop and Slack/Teams/Safari probes to Post-MVP.
- **ADR-007 (Claude-Style Verbal Skills & Specialized Sub-Agents — `SPEC-10`)**: Support progressive-disclosure `SKILL.md` skills and scoped sub-agents. Start in MVP with high-level recognized verbal invocations (e.g., *"Mimir, show me..."* opening a local browser tab to Google Search results) plus surfacing matched retrieval/context skills cleanly in the Popover HUD.
- **ADR-008 (Post-STT Credential, PIN & Spoken-Secret Redaction Chokepoint — `SPEC-11`)**: Enforce a mandatory `< 100 µs` deterministic pure-Rust filter (`aho-corasick` + linear `RegexSet` DFA + spoken-digit normalization) immediately after local STT via an opaque `GuardedText` newtype, scrubbing passwords, PINs, OTPs, payment cards, SSNs, and API keys before any text enters the EventBus, LLMs, search URLs, or SQLite — and automatically unlinking the corresponding `.ogg` disk segment on hit.
- **ADR-009 (Split `mimird` Headless Daemon & Ephemeral Attachable HUD — `SPEC-00`, `SPEC-08`, `v1.1`)**: Separate the always-on background audio/STT/brain/connector service into a pure-Rust, zero-WebKit `mimird` daemon serving `UiSnapshot` / `MimirEvent` / `UiCommand` over a `0600` Unix domain socket (`mimir-ipc`), so closing the Popover HUD tears down all `WKWebView` XPC helper processes completely (`< 20 MB` idle RSS) without interrupting audio capture or sliding-window memory.
- **ADR-010 (Option D Timeline Rail + Tinted Running-Summary Inset + Soft De-Blur HUD — `SPEC-07`, `SPEC-04`, `v1.1`)**: Replace Zone 2's segregated bucket lists and IM chat bubbles with a unified chronological **Timeline Rail** (`2 px` color-coded semantic left rail + timestamp gutter) where every spoken block opens with an obvious **Tinted Inset** progressive running summary directly above its prefix-locked live transcription, using **Soft De-Blur** token transitions (`prefers-reduced-motion` compliant) and advancing cleanly down the rail from statement to statement.

---

## 7. Non-Goals (Out of Scope for MVP)

- Capturing system/loopback audio (other meeting participants' voices) — Granola handles full meeting audio; Mimir focuses on your specific microphone + Granola context in MVP (system audio capture via `ScreenCaptureKit` is a clean Post-MVP extension).
- Cloud sync of raw audio recordings — all raw audio stays strictly local on disk.
- Autonomous external side effects (sending emails, editing docs, posting to Slack, modifying calendar events) — MVP actions are strictly read/retrieve, open locally, or ask the user via pop-up.
- Building Android/Linux UI shells during MVP — MVP verifies cross-platform compilation of `mimir-core` + portable crates, while shipping the macOS Apple Silicon app first.
