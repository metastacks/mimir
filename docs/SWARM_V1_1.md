# Mimir `v1.1` — WOPR OpenShell / OpenCode Swarm Playbook

This playbook is the canonical handoff specification for **WOPR Zone 1 (`opencode-orchestrator`)** driving **Zone 3 (`OpenShell 0.1.10` `build-heavy` sandboxes)** via the `wopr-agent` Remote MCP server (`12` verbs including `wait_for_tasks`).

Authoritative specs are already merged on `main` (`SPEC-00`–`SPEC-12`, `ADR-009`, `ADR-010`, `AC-001`–`AC-059`).

---

## Orchestrator Operating Rules (Zone 1)

1. **Profile**: Use `profile: "build-heavy"` (`4 CPU / 12Gi` on `gpu-0`, shared `sccache-cache` WebDAV enabled automatically via `./scripts/wopr-verify.sh`).
2. **Repo**: `repo: "https://github.com/metastacks/mimir.git"`, base `branch: "main"` (each worker creates and pushes its own `feat/*` branch via `github-wopr` and opens a PR).
3. **Hard Stage Gate (Baseline First)**: Launch **Wave 0 (`E0`)** solo first. Wait via `wait_for_tasks(ids=[E0], mode="all")`. Do **NOT** launch Wave 1 (`W1`–`W5`) until `E0` is merged into `main` (so `eval/baselines/v1_0_mvp_baseline.json` and the additive `mimir-core` `v1.1` event fields exist on `main`).
4. **Parallel Independence (Wave 1)**: Launch **`W1`, `W2`, `W3`, `W4`, `W5` simultaneously** (`5 × 4 CPU / 12Gi = 20 CPU / 60Gi`), then call `wait_for_tasks(ids=[W1, W2, W3, W4, W5], mode="all", timeout_secs=600)` (repeat `wait_for_tasks` if `timed_out: true`). If any single worker fails or pauses in `waiting-for-input`, inspect `get_task_logs(id)` and recover ONLY that worker via `send_task_message(id, ...)` without restarting the others.
5. **Combine Phase (Wave 2 — `W6`)**: Once all five Wave-1 branches (`feat/w1-earshot-cascade`, `feat/w2-spoken-language-gate`, `feat/w3-mimird-ipc`, `feat/w4-zero-poll-platform`, `feat/w5-timeline-rail-hud`) are green and pushed, launch **one Combine Sandbox (`W6`)** that fetches and merges all five branches onto `feat/v1-1-integration`, wires `mimir-app` + `macos/` + `mimir-harness` (`06_v1_1_running_interpretation.yaml`), runs `./scripts/wopr-verify.sh` + `mimir-eval compare`, and opens the unified `v1.1` integration PR.
6. **Non-Negotiable Invariants (`AGENTS.md`)**:
   - Raw unscreened STT strings MUST NEVER escape `mimir-stt` (all downstream text is `mimir_core::GuardedText`).
   - Zero `sh -c` / `bash -c` / `gws` subprocesses.
   - `mimir-core` has zero sibling/UI/OS deps; portable crates never import `mimir-ui`, `mimir-platform`, `dioxus`, or `objc2`.

---

## Wave 0 — Stage Gate `E0` (Baseline Evaluation Harness + Additive `mimir-core` Contracts)

- **Name**: `mimir-e0-eval`
- **Branch to push**: `feat/e0-eval-baseline`
- **Owned Files**:
  - `Cargo.toml` (register `crates/mimir-eval`)
  - `crates/mimir-core/src/events.rs` (additive `v1.1` fields ONLY: `TranscriptEvent::Partial` `confirmed_prefix`/`volatile_tail`/`revision` with `#[serde(default)]`, `BlockRefinementState`, `BrainEvent::BlockRefined`, `utterance_ids` on `InterpretationNote`/`ContextItemsSurfaced`, `UiSnapshot` struct — preserving 100% backward compatibility with all existing tests)
  - `crates/mimir-eval/**`
  - `scripts/fetch-eval-corpus.py`
  - `eval/corpus_manifest.toml`, `eval/scenarios/*.toml`, `eval/baselines/v1_0_mvp_baseline.json`, `eval/reports/v1_0_baseline.md`
- **`verify_cmd`**:
  ```bash
  python3 ./scripts/fetch-eval-corpus.py && ./scripts/wopr-verify.sh && cargo run --release -p mimir-eval -- verify-repeatability --corpus /tmp/mimir-eval-corpus --out eval/baselines/v1_0_mvp_baseline.json
  ```
- **Worker Prompt**:
  > Read `AGENTS.md`, `specs/12-evaluation-and-benchmark-harness.md`, `specs/02-streaming-stt-and-tts.md`, `specs/04-sliding-window-brain-and-batching.md`, and `specs/08-mvp-roadmap-and-acceptance.md`. Create branch `feat/e0-eval-baseline` from `main`.
  > 1. Add the additive `v1.1` contract fields in `crates/mimir-core/src/events.rs` (`confirmed_prefix`/`volatile_tail`/`revision` on `TranscriptEvent::Partial`, `BlockRefinementState` & `BrainEvent::BlockRefined`, `utterance_ids` anchors on `InterpretationNote` and `ContextItemsSurfaced`, and `UiSnapshot`), updating existing call sites/constructors minimally so the workspace stays green.
  > 2. Implement `scripts/fetch-eval-corpus.py` and `eval/corpus_manifest.toml` downloading a compact (<=30 MB) SHA-256-pinned public WAV corpus exclusively from GitHub (`ggml-org/whisper.cpp`, `k2-fsa/sherpa-onnx`, `snakers4/silero-vad`, `karolpiczak/ESC-50`) into `/tmp/mimir-eval-corpus`.
  > 3. Implement `crates/mimir-eval` (`run`, `verify-repeatability`, `compare`, `report`) driving the real production crate pipeline across all 4 pillars (`SPEC-12` §3, `REQ-EVL-01`–`04`, `AC-050`–`051`) and write `eval/baselines/v1_0_mvp_baseline.json` + `eval/reports/v1_0_baseline.md`.
  > 4. Ensure `verify_cmd` exits 0, commit atomically, push `feat/e0-eval-baseline`, and open a PR against `main`.

---

## Wave 1 — 5 Independent Parallel Tracks (Launch After `E0` Merges to `main`)

### Track `W1` — Stage-0 Pre-Resampler Floor & Stage-1 `earshot` Micro-VAD (`mimir-audio`)
- **Name**: `mimir-w1-audio`
- **Branch**: `feat/w1-earshot-cascade`
- **Owned Files**: `crates/mimir-audio/**` ONLY (plus `Cargo.lock` if adding `earshot`).
- **`verify_cmd`**:
  ```bash
  python3 ./scripts/fetch-eval-corpus.py && ./scripts/wopr-verify.sh && cargo run --release -p mimir-eval -- compare --corpus /tmp/mimir-eval-corpus --baseline eval/baselines/v1_0_mvp_baseline.json --require-silence-cpu-drop-pct 70 --require-onset-recall 0.98
  ```
- **Worker Prompt**:
  > Read `AGENTS.md`, `specs/01-audio-capture-and-recording.md` (`REQ-AUD-06`, `REQ-AUD-07`), and `specs/08-mvp-roadmap-and-acceptance.md` (`AC-052`, `AC-053`). Create branch `feat/w1-earshot-cascade` from `main`. Touch ONLY `crates/mimir-audio/**` (and `Cargo.lock`).
  > Implement: (1) raw-rate 3-second circular pre-roll + Stage-0 integer/SIMD `< -42 dBFS` noise floor gate skipping `StreamingResampler` during silence and retroactively resampling the 3 s pre-roll on onset; (2) Stage-1 `earshot` micro-VAD (`no_std`, `16 ms` frames) gating `SileroHybridVad` and firing an `AudioWakeNotify` (`Arc<tokio::sync::Notify>`) edge wakeup only after `>= 120 ms` sustained voice activity; (3) `AudioCascadeTelemetry` stage counters wired cleanly for `mimir-eval`. Push `feat/w1-earshot-cascade` and open a draft PR.

### Track `W2` — Stage-2 Spoken-Language Gate & `LocalAgreement-2` Prefix Split (`mimir-stt`)
- **Name**: `mimir-w2-stt`
- **Branch**: `feat/w2-spoken-language-gate`
- **Owned Files**: `crates/mimir-stt/**` ONLY.
- **`verify_cmd`**:
  ```bash
  python3 ./scripts/fetch-eval-corpus.py && ./scripts/wopr-verify.sh && cargo run --release -p mimir-eval -- compare --corpus /tmp/mimir-eval-corpus --baseline eval/baselines/v1_0_mvp_baseline.json --max-noise-stt-leak 0.05
  ```
- **Worker Prompt**:
  > Read `AGENTS.md`, `specs/02-streaming-stt-and-tts.md` (`REQ-STT-05`), `specs/11-privacy-and-secret-redaction-guard.md`, and `specs/08-mvp-roadmap-and-acceptance.md` (`AC-054`, `AC-055`). Create branch `feat/w2-spoken-language-gate` from `main`. Touch ONLY `crates/mimir-stt/**`.
  > Implement: (1) `SpokenLanguageGate` trait in front of Stage-3 STT with a portable pure-Rust harmonicity + `3–8 Hz` syllable-modulation gate (plus `#[cfg(target_os = "macos")]` ANE adapter seam) holding ESC-50 `noise_stt_leak_rate <= 5%` and `0.0` hallucinations; (2) `LocalAgreement-2` streaming partial stabilizer computing `(confirmed_prefix, volatile_tail, revision)` — strictly piping the full concatenated hypothesis through `SpeechGuard` BEFORE splitting so secrets spanning the boundary are 100% redacted. Push `feat/w2-spoken-language-gate` and open a draft PR.

### Track `W3` — `mimir-ipc` `0600` Unix Socket Daemon Host & `EventBus` Client Bridge
- **Name**: `mimir-w3-ipc`
- **Branch**: `feat/w3-mimird-ipc`
- **Owned Files**: `crates/mimir-ipc/**` (new portable crate) and `Cargo.toml` workspace member addition ONLY. *(Do not edit `mimir-ui` or `mimir-app`.)*
- **`verify_cmd`**:
  ```bash
  ./scripts/wopr-verify.sh && cargo test -p mimir-ipc -- --nocapture
  ```
- **Worker Prompt**:
  > Read `AGENTS.md`, `specs/00-architecture-and-stack.md` (`REQ-IPC-01`, `REQ-IPC-02`, `ADR-009`), and `specs/08-mvp-roadmap-and-acceptance.md` (`AC-056`, `AC-057`). Create branch `feat/w3-mimird-ipc` from `main`. Touch ONLY `crates/mimir-ipc/**` and workspace `Cargo.toml`.
  > Implement portable crate `mimir-ipc` (depends ONLY on `mimir-core` + `tokio`/`serde`/`serde_json`/`anyhow`/`tracing`, zero UI/OS-GUI deps): (1) length-prefixed JSON framing over `tokio::net::UnixListener`/`UnixStream` enforcing `0600` socket permissions, stale-socket probe/unlink, and reconnect backoff; (2) `IpcDaemonHost` maintaining a live `UiSnapshot` hydrated on client connect, gating `bus.set_ui_visible(client_count > 0)`, streaming `MimirEvent` deltas, and forwarding `UiCommand` frames back onto `EventBus`; (3) `IpcClientBridge` exposing transparent `EventBus` semantics to `mimir-ui` with thorough async round-trip unit tests. Push `feat/w3-mimird-ipc` and open a draft PR.

### Track `W4` — Zero-Polling CoreAudio / IOKit Listeners & Split LaunchAgent (`mimir-platform`)
- **Name**: `mimir-w4-platform`
- **Branch**: `feat/w4-zero-poll-platform`
- **Owned Files**: `crates/mimir-platform/**` ONLY.
- **`verify_cmd`**:
  ```bash
  ./scripts/wopr-verify.sh && cargo test -p mimir-platform -- --nocapture
  ```
- **Worker Prompt**:
  > Read `AGENTS.md`, `specs/07-ui-menubar-popover-and-adhd-reel.md` (`REQ-PLT-01`, `REQ-PLT-02`), and `specs/08-mvp-roadmap-and-acceptance.md` (`AC-058`). Create branch `feat/w4-zero-poll-platform` from `main`. Touch ONLY `crates/mimir-platform/**`.
  > Implement: (1) interrupt-driven `PlatformEventStream` (`tokio::sync::mpsc::Receiver<SystemMonitorEvent>`) using native CoreAudio `AudioObjectAddPropertyListener` and sleep/wake notification hooks under `#[cfg(target_os = "macos")]` with a deterministic channel-driven implementation and unit tests on Linux/CI; (2) split `LaunchAgentManager` targeting headless `mimird` (`io.mimir.daemon.plist`, E-core `QOS_CLASS_UTILITY` helper) plus detached ephemeral HUD spawn helper (`spawn_detached_hud_client`). Push `feat/w4-zero-poll-platform` and open a draft PR.

### Track `W5` — Option D Timeline Rail + Tinted Inset + Soft De-Blur HUD & Progressive Block Summary (`mimir-ui` + `mimir-brain`)
- **Name**: `mimir-w5-hud`
- **Branch**: `feat/w5-timeline-rail-hud`
- **Owned Files**: `crates/mimir-ui/**` and `crates/mimir-brain/**` ONLY.
- **`verify_cmd`**:
  ```bash
  ./scripts/wopr-verify.sh && cargo test -p mimir-ui -p mimir-brain -- --nocapture
  ```
- **Worker Prompt**:
  > Read `AGENTS.md`, `specs/07-ui-menubar-popover-and-adhd-reel.md` (`REQ-UI-09`–`REQ-UI-12`, §5.1, `ADR-010`), `specs/04-sliding-window-brain-and-batching.md` (`REQ-BRN-08`), and `specs/08-mvp-roadmap-and-acceptance.md` (`AC-040`–`AC-044`). Create branch `feat/w5-timeline-rail-hud` from `main`. Touch ONLY `crates/mimir-ui/**` and `crates/mimir-brain/**`.
  > 1. In `mimir-brain`: emit progressive `BrainEvent::BlockRefined { block_id, utterance_ids, running_summary: GuardedText, state, revision }` (`Forming` → `Refining` → `Settled`, handling mid-thought self-corrections cleanly via Tier-1 LLM + deterministic `LocalHeuristicLlmProvider` fallback) and attach originating `utterance_ids` to `InterpretationNote` and `ContextItemsSurfaced`.
  > 2. In `mimir-ui`: replace Zone 2's segregated lists and IM chat bubbles with the unified chronological **Option D Timeline Rail** (`TimelineBlock` model coalescing `< 4.0 s` same-mode utterances, `40 px` timestamp gutter + `2 px` semantic left rail) topped on each block by the **Tinted Inset** running summary (`✦ Refining…` / `✦ Updated` / `✦ Summary`) directly above the full live transcription; implement LCP+LCS word-level token diffing with **Soft De-Blur** CSS transitions (`prefers-reduced-motion` fallback, `<= 20 Hz` coalesced updates, `0%` hidden render); anchor context chips, skill ribbons, `[REDACTED:*]` pills, and streamed `BrainEvent::AssistantStreamDelta` replies chronologically inside their originating block; add smart auto-scroll with `↓ Jump to live` pause and `Enter`-to-send on the input box.
  > 3. Add full portable unit tests proving `AC-040`–`AC-044` (must compile and pass both headless Linux CI without `desktop-shell` and with `desktop-shell`). Push `feat/w5-timeline-rail-hud` and open a draft PR.

---

## Wave 2 — Ephemeral Combine & Integration Phase (`W6`)

- **Name**: `mimir-w6-combine`
- **Branch**: `feat/v1-1-integration`
- **Depends on**: All 5 Wave-1 branches (`feat/w1-earshot-cascade`, `feat/w2-spoken-language-gate`, `feat/w3-mimird-ipc`, `feat/w4-zero-poll-platform`, `feat/w5-timeline-rail-hud`) pushed to `origin`.
- **`verify_cmd`**:
  ```bash
  python3 ./scripts/fetch-eval-corpus.py && ./scripts/wopr-verify.sh && cargo run --release -p mimir-eval -- compare --corpus /tmp/mimir-eval-corpus --baseline eval/baselines/v1_0_mvp_baseline.json --require-silence-cpu-drop-pct 75 --require-onset-recall 0.98 --max-noise-stt-leak 0.05 --report eval/reports/v1_1_comparison.md
  ```
- **Worker Prompt**:
  > Read `AGENTS.md` and `specs/08-mvp-roadmap-and-acceptance.md` (`AC-059`). Create `feat/v1-1-integration` from `main`, fetch and merge `origin/feat/w1-earshot-cascade`, `origin/feat/w2-spoken-language-gate`, `origin/feat/w3-mimird-ipc`, `origin/feat/w4-zero-poll-platform`, and `origin/feat/w5-timeline-rail-hud` cleanly (resolving any `Cargo.toml`/`Cargo.lock` merge cleanly).
  > 1. Split `crates/mimir-app` into `mimird` (headless daemon binary, zero `mimir-ui`/`dioxus`/`WebKit` linkage, wired to Stage-0/1/2/3 cascade + `PlatformEventStream` + `IpcDaemonHost`) and `mimir` (tray/HUD/CLI client attaching via `IpcClientBridge`, auto-starting `mimird` when needed).
  > 2. Update `crates/mimir-harness/src/main.rs` (register `mimir-ipc` in Gate 2 portable DAG list + add `fixtures/scenarios/06_v1_1_running_interpretation.yaml` covering `AC-040`–`AC-044` and `AC-052`–`AC-059`).
  > 3. Update `macos/scripts/build-app.sh` to bundle both `Contents/MacOS/mimir` and `Contents/MacOS/mimird`.
  > 4. Run `verify_cmd` until exit 0, commit `eval/reports/v1_1_comparison.md`, push `feat/v1-1-integration`, and open the unified `v1.1` PR against `main`.

---

## Single-Prompt Handoff to Zone 1 (`wopr tui` or `wopr web`)

```text
Orchestrate the Mimir v1.1 swarm on https://github.com/metastacks/mimir.git (base branch: main) strictly following docs/SWARM_V1_1.md and specs/08-mvp-roadmap-and-acceptance.md §5.5.

1. Launch Wave 0 (E0: mimir-e0-eval, profile build-heavy) first and block with wait_for_tasks until it completes. Pause and report E0's PR URL and baseline metrics so I can merge E0 to main.
2. Once I confirm E0 is merged, fan out Wave 1 (W1..W5 in parallel, profile build-heavy) and block with wait_for_tasks(mode="all", timeout_secs=600). If any single worker fails or needs input, inspect get_task_logs and nudge only that worker with send_task_message.
3. Once all five Wave-1 branches are pushed and green, launch Wave 2 (W6: mimir-w6-combine, profile build-heavy) to combine all 5 branches, wire mimird + ephemeral HUD + harness scenario 06, run the full v1.1 eval comparison, and report the final PR URL and scorecard.
```
