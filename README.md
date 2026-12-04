# Mimir

**Mimir** is a lightweight, energy-efficient, always-on ambient audio intelligence and context companion written in Rust. Starting on **macOS (Apple Silicon)** as a background menu bar application — and architected from day one for **Linux** and **Android** portability — Mimir continuously listens to a designated microphone, archives compressed speech to disk, streams local-first transcriptions, understands your live situational context (Google Calendar, Google Meet, Granola, and conference mute state), invokes verbal skills, and quietly surfaces relevant knowledge without getting in your way.

> **Current Phase: MVP Implemented & Verified (`AC-001`–`AC-034` Passing)**  
> All specifications under [`specs/`](specs/) remain synchronized as the source of truth.

## Quick Start (macOS Apple Silicon)

### Prerequisites
- Rust toolchain (`rustc` / `cargo`)
- `cmake`, `pkg-config`, `opus`, and `librsvg` (`brew install cmake pkg-config opus librsvg`)

### Run from Source
```bash
# Run full workspace unit tests and all 5 automated verification gates
cargo test --workspace
cargo run -p mimir-harness

# Run live diagnostics (mic inputs, secret guard, Metal model, gws crate, Obsidian, skills)
cargo run --release -p mimir-app -- --doctor

# Launch menu bar companion with Popover HUD open
cargo run --release -p mimir-app -- --open
```

### Build & Install Signed Native macOS Bundle (`/Applications/Mimir.app`)
```bash
# Generates AppIcon.icns, builds release binary, signs with your Developer ID Application
# certificate (or ad-hoc fallback), verifies with codesign, and installs to /Applications
make -C macos install
```

---

## Core Capabilities (MVP)

1. **Energy-Efficient Always-On Listening & Disk Archiving** — Pin a specific microphone, run ultra-low-power Voice Activity Detection (VAD) on Apple Silicon efficiency cores, and archive compact VAD-gated Opus audio segments + transcripts locally.
2. **Streaming Local-First Speech-to-Text (STT) + Post-STT Secret Guard** — Reuse battle-tested Rust STT crates (`sherpa-onnx` streaming partials + `transcribe-rs` with Parakeet TDT v3 CoreML / Whisper Metal) piped immediately through a `< 100 µs` deterministic **`mimir-guard`** chokepoint (`GuardedText`) that scrubs spoken passwords, PINs, OTPs, payment cards, SSNs, and API keys (and unlinks `.ogg` audio on hit) before anything leaves the speech processor.
3. **Situational Context & Mute-State Side Channel** — Correlate scheduled meetings (Google Calendar), active Google Meet tabs (Chrome / Brave / Arc), and Granola meeting status. When you are **muted on a call** and speak into your mic, Mimir boosts attention to recognize side-channel requests.
4. **Sliding-Window AI Brain & Event-Driven Batching** — Maintain a bounded dual-horizon understanding of the active conversation, batch inference on semantic boundaries to conserve tokens and battery, and route direct requests with zero delay.
5. **In-Process `google-workspace` Crate & Declarative Plugin Descriptors** — Embed the **`google-workspace`** Rust library crate (from [`googleworkspace/cli`](https://github.com/googleworkspace/cli)) directly in-process (zero shell commands!) alongside declarative MCP (`rmcp`) and structured CLI/local descriptors for **Granola**, **Obsidian**, and **`slmrs`**.
6. **Claude-Style Verbal Skills & Safe Local Actions** — Progressive-disclosure `SKILL.md` skills and specialized sub-agents, starting in MVP with high-level verbal invocations like *"Mimir, show me..."* (opening a browser tab to Google Search results), opening Workspace/Obsidian docs, and non-focus-stealing interactive pop-up questions.
7. **Menu Bar Popover HUD + "ADHD Context Reel"** — Toggle or pin a sleek top-right Dioxus 0.7+ HUD from the menu bar to watch live transcription, agent interpretation, skill pills, and context cards — anchored at the bottom by a persistent 2–3 bullet **ADHD Context Reel** (*Right Now · Came From · Open Loop*).

---

## Specification Suite

Machine-readable registry: [`specs/manifest.yaml`](specs/manifest.yaml)

| ID | Specification | Scope | Status |
|---|---|---|---|
| `SPEC-00` | [Architecture, Workspace & Toolkit Stack](specs/00-architecture-and-stack.md) | Crate topology, cross-platform strategy, reusable Rust precedents, locked ADRs | `verified` |
| `SPEC-01` | [Audio Capture, VAD & Disk Recording](specs/01-audio-capture-and-recording.md) | `cpal`, mic pinning, Silero VAD, power budget, Opus archiving, retention | `verified` |
| `SPEC-02` | [Streaming STT & TTS Pipeline](specs/02-streaming-stt-and-tts.md) | Local Apple Silicon STT (`transcribe-rs` / `sherpa-onnx`), traits, cloud/TTS hooks | `verified` |
| `SPEC-03` | [Context Awareness, Mute Detection & Addressing](specs/03-context-and-mute-awareness.md) | Google Meet + Calendar + Granola, mute sensing, verbal skill & attention fusion | `verified` |
| `SPEC-04` | [Sliding-Window Brain & Event Batching](specs/04-sliding-window-brain-and-batching.md) | Dual-horizon memory, event batching, tiered LLM routing, ADHD Reel schema | `verified` |
| `SPEC-05` | [Context Connectors & Ambient Retrieval](specs/05-connectors-and-ambient-retrieval.md) | In-process `google-workspace` crate, Granola MCP, Obsidian, `slmrs` | `verified` |
| `SPEC-06` | [Agent Actions, Pop-up Prompts & Safety](specs/06-agent-actions-and-safety.md) | Google Search / URL open, file/Obsidian open, pop-up questions, `PolicyGate` | `verified` |
| `SPEC-07` | [UI: Menu Bar, Popover HUD & ADHD Context Reel](specs/07-ui-menubar-popover-and-adhd-reel.md) | Dioxus 0.7+ / `tray-icon`, macOS `NSPanel`, live transcript, skill pills, ADHD Reel | `verified` |
| `SPEC-08` | [MVP Roadmap & Acceptance Criteria](specs/08-mvp-roadmap-and-acceptance.md) | Phased delivery milestones, post-MVP roadmap, Gherkin `AC-001`–`AC-034` | `verified` |
| `SPEC-09` | [Agentic Harness & Verification Contract](specs/09-agent-harness-and-verification.md) | Spec-driven workflow, deterministic replay fixtures, CI & no-shell gates | `verified` |
| `SPEC-10` | [Verbal Skills, Specialized Agents & Plugin Descriptors](specs/10-skills-agents-and-plugin-descriptors.md) | `SKILL.md` catalog, `"Mimir, show me..."`, scoped sub-agents, `plugin.toml` | `verified` |
| `SPEC-11` | [Spoken-Secret, PIN & Credential Redaction Guard](specs/11-privacy-and-secret-redaction-guard.md) | `< 100 µs` post-STT PIN/password/API-key scrubber (`GuardedText`) + `.ogg` scrub | `verified` |
