---
id: SPEC-09
title: Agentic Harness & Verification Contract
status: verified
phase: mvp
depends_on:
  - SPEC-08
crates:
  - mimir-harness
---

# SPEC-09: Agentic Harness & Verification Contract

## 1. Purpose

Mimir is intentionally designed so an **agentic development harness** (autonomous coding, testing, and review agents) can continuously watch `specs/`, understand exact behavioral contracts, implement features crate-by-crate, verify acceptance criteria deterministically without live hardware, and safely extend functionality over time without architectural drift.

---

## 2. Requirements

- `REQ-HRN-01`: `specs/manifest.yaml` MUST serve as the single machine-readable source of truth mapping specs, ADR statuses, crate ownership, requirement IDs (`REQ-*`), and acceptance criteria (`AC-*`).
- `REQ-HRN-02`: `mimir-harness` MUST execute deterministic, end-to-end **headless scenario replays** (pre-recorded audio fixtures + timestamped simulated Calendar/Mute/Granola/Connector events) in CI without requiring a microphone, macOS GUI session, or live cloud API keys.
- `REQ-HRN-03`: The harness MUST automatically verify architectural invariants (crate DAG boundaries, cross-platform compilation of core crates, zero secrets in logs/DB, bounded prompt sizes, and spec-to-test traceability) on every change.

---

## 3. Spec-Driven Agentic Development Loop

Every feature addition or behavioral change in Mimir follows a strict **Spec-First** loop so specs never go stale:

```mermaid
flowchart LR
    A["1. Propose / Edit Spec<br/>(specs/XX-*.md + manifest.yaml)"] --> B["2. Human Review & Approve<br/>(status: review -> approved)"]
    B --> C["3. Agentic Harness Reads<br/>manifest.yaml + Trait Contracts"]
    C --> D["4. Implement Crate Changes<br/>+ Replay Fixtures / Tests"]
    D --> E["5. Harness Gate Checks<br/>(DAG · Cross-Compile · AC Replay · Perf)"]
    E -- "Fail" --> D
    E -- "Pass" --> F["6. Mark Spec Implemented/Verified<br/>+ Human PR Review"]
```

### Spec Lifecycle States (`manifest.yaml`)
- `draft` — Initial exploration; agent harness MUST NOT implement.
- `review` — Ready for human architecture/behavior review; agent harness MUST NOT implement while `implementation_allowed: false` or spec is not `approved`.
- `approved` — Behavior and ADRs locked; agent harness may pick up dependent crates in topological order (`depends_on`).
- `implemented` — Code and unit tests written; awaiting full `AC-*` verification.
- `verified` — All mapped `AC-*` tests pass in `mimir-harness` and benchmarks meet budgets.

---

## 4. Deterministic Replay Fixture Format (`fixtures/`)

To make an always-on voice & context assistant fully testable by AI agents without speaking into a laptop mic during Zoom calls, `mimir-harness` drives `mimir-core` through declarative **Scenario Fixtures**:

```text
fixtures/
└── scenarios/
    ├── 01_ac009_muted_side_channel.yaml      # Timeline: Meet starts -> Mute ON -> speech -> assert DirectToMimir
    ├── 02_ac010_unmuted_meeting_guard.yaml   # Timeline: Meet unmuted -> speech -> assert MeetingSpeech, 0 actions
    ├── 03_ac028_show_me_skill_and_guard.yaml # Timeline: Spoken secret + "Mimir, show me..." -> redacted search URL
    ├── 04_ac022_prompt_injection_blocked.yaml # Timeline: Untrusted snippet -> assert PolicyGate blocks unrequested URL
    ├── 05_scout_and_remember.yaml            # Timeline: "Mimir, remember..." -> guarded remember-note slmrs invocation
    └── 06_v1_1_running_interpretation.yaml   # v1.1: 48 kHz Stage-0/1 cascade + noise probe + block settle (AC-040..044, AC-052..059)
```

`v1.1` scenarios may additionally declare the cascade/HUD keys the runner
understands: `source_sample_rate` (route the waveform through the production
`StreamingResampler` so Stage-0 gates silence and flushes the 3 s pre-roll),
`leading_silence_ms` / `trailing_silence_ms`, `push_noise_probe` (adversarial
broadband noise must never reach a Final transcript — Stage-1 withhold or
Stage-2 discard), `settle_quiet_after_ms` (drive `BlockRefined`
Forming → Refining → Settled via quiet ticks), and the matching
`expect_stage0_*` / `expect_stage1_*` / `expect_timeline_blocks` /
`expect_block_state` / `expect_block_summary_nonempty` /
`expect_hud_follows_live_edge` assertions.

### Example Scenario Timeline (`ac_009_muted_side_channel.yaml`)
```yaml
id: AC-009
description: "Muted side-channel request during Google Meet triggers DirectToMimir"
mocks:
  calendar:
    - title: "Q3 Architecture Sync"
      start_offset_secs: -300
      end_offset_secs: 1500
      attendees: ["kelly@example.com", "preston@example.com"]
  connectors:
    google_sheets:
      - id: "sheet_123"
        title: "H1/Q3 Enablement Matrix"
        url: "https://docs.google.com/spreadsheets/d/sheet_123"
steps:
  - at_ms: 0
    inject: { context_probe: { platform: "GoogleMeet", in_call: true, mute: "Muted", confidence: "High" } }
  - at_ms: 500
    inject: { audio_file: "fixtures/audio/speech_mimir_open_sheet_16k.wav" }
  - at_ms: 4000
    assert:
      - addressing_class: "DirectToMimir"
      - action_outcome: { Executed: { url: "https://docs.google.com/spreadsheets/d/sheet_123" } }
      - adhd_reel_max_words: { right_now: 16, where_we_came_from: 16 }
```

---

## 5. Automated Harness Verification Gates

When an agentic harness (local macOS, GitHub Actions CI `.github/workflows/ci.yml`, or WOPR OpenShell `build-heavy` sandboxes) validates a PR or phase milestone, it executes `./scripts/wopr-verify.sh` (`cargo test --workspace` -> `cargo clippy --workspace --all-targets -- -D warnings` -> `cargo run -p mimir-harness` -> `cargo run -p mimir-app -- --headless-check`):

| Gate | What It Checks | Enforces |
|---|---|---|
| **1. Manifest & Bidirectional Traceability Check** | Every `SPEC-*`, `REQ-*`, and `AC-*` in `manifest.yaml` resolves to an existing spec section, **and** every `REQ-*` / `AC-*` defined anywhere in `specs/*.md` is registered in `manifest.yaml`. | Zero orphan requirements, undocumented features, or unindexed spec IDs. |
| **2. Crate Boundary & Portability Lint** | Inspects `Cargo.toml` dependency graph: verifies `mimir-core` has zero sibling/UI/OS deps, portable crates (incl. the v1.1 `mimir-ipc`) never import `mimir-ui`/`mimir-platform`/`dioxus`/`objc2`, the headless `mimir-daemon` crate never links the UI stack (`AC-059`), and headless Linux builds succeed via `mimir-ui/desktop-shell` feature gating. | `REQ-ARCH-01`, `REQ-ARCH-05`, `REQ-IPC-01`, `SPEC-00` DAG invariants. |
| **3. Scenario Replay Suite** | Runs all 6 `fixtures/scenarios/*.yaml` scenarios headlessly end-to-end across `mimir-audio`, `mimir-stt`, `mimir-guard`, `mimir-context`, `mimir-brain`, `mimir-skills`, `mimir-actions`, and `mimir-ui`. | `AC-001`..`AC-059` behavioral correctness. |
| **4. Safety, Post-STT Guard, No-Shell & Secret Scan** | Executes spoken PIN/password/card/API-key redaction fixtures (`AC-031`..`AC-033`), prompt-injection fixtures (`AC-022`), symlink-escape tests for `OpenFile`, static AST/grep checks forbidding `GuardedText` bypasses, `sh -c` shell interpolation, or `gws` CLI spawning (`AC-027`, `AC-029`, `AC-034`), and asserts zero secrets appear in test SQLite DBs, `.ogg` files, configs, or logs. | `REQ-GRD-01`..`05`, `REQ-CON-03`, `REQ-CON-05`, `REQ-SKL-04`, `AC-019`, `AC-022`, `AC-027`, `AC-029`, `AC-031`..`034`. |
| **5. Performance & Allocation Budget (Bench)** | Benchmarks `mimir-guard` (`< 100 µs`/utterance), VAD loop allocations (zero allocs in audio callback path), Opus compression ratio, Obsidian FTS5 `< 50 ms` query latency, and local STT RTF (`< 0.3x` real-time on Apple Silicon). | `REQ-GRD-02`, `REQ-AUD-02`, `REQ-AUD-03`, `REQ-STT-02`, `REQ-CON-03`. |

---

## 6. Extending Mimir Safely with Future Specs

When adding new capabilities post-MVP (e.g., Linux adapter, Android app, TTS voice-back, Jira/Slack connectors, or exposing Mimir as an MCP server):
1. Create a new numbered spec (`specs/10-<feature>.md`) with YAML frontmatter (`status: draft`, `phase: v1.x`, `depends_on`, `crates`, `acceptance_criteria`).
2. Register it in `specs/manifest.yaml` along with any new `ADR-*` records.
3. Add corresponding deterministic fixtures under `fixtures/scenarios/`.
4. Only after the spec moves to `approved` should an agentic harness begin implementing against it.
