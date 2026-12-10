---
id: SPEC-12
title: Evaluation & Benchmark Harness (mimir-eval)
status: approved
phase: v1.1
depends_on:
  - SPEC-00
  - SPEC-01
  - SPEC-02
  - SPEC-03
  - SPEC-04
  - SPEC-09
  - SPEC-11
crates:
  - mimir-eval
acceptance_criteria:
  - AC-050
  - AC-051
---

# SPEC-12: Evaluation & Benchmark Harness (`mimir-eval`)

## 1. Purpose

Establish an **objective, deterministic, repeatable baseline and regression gate** over publicly available real-world voice, multi-speaker, silence, and adversarial environmental-noise datasets so every `v1.1` optimization (4-stage low-power audio cascade, split `mimird` daemon, `LocalAgreement-2` streaming stability, and progressive running-summary interpretation) is evaluated quantitatively against the locked `v1.0` baseline before merging.

> **Hard Stage Gate (Baseline First)**: Zero `v1.1` implementation tracks (`W1`–`W6`) may merge until **Track `E0`** materializes `crates/mimir-eval`, verifies repeatable deterministic metrics (`< 0.1%` variance across back-to-back runs) on current `v1.0` `main`, and locks `eval/baselines/v1_0_mvp_baseline.json`.

---

## 2. Requirements

- `REQ-EVL-01`: `mimir-eval` MUST fetch and verify a compact (`<= 30 MB`), 100% SHA-256-pinned public evaluation corpus (`eval/corpus_manifest.toml` via `scripts/fetch-eval-corpus.py`) hosted exclusively on WOPR-egress-compatible GitHub origins (`github.com`, `raw.githubusercontent.com`, `*.githubusercontent.com`), spanning clean reference speech (`ggml-org/whisper.cpp`, `k2-fsa/sherpa-onnx` LibriSpeech waves), multi-speaker / attenuated speaker-bleed clips, natural pause/workday cadence streams (`snakers4/silero-vad`), and curated `karolpiczak/ESC-50` non-speech adversarial noise (`keyboard_typing`, `mouse_click`, `coughing`, `laughing`, `breathing`, `clock_tick`, `vacuum_cleaner`, `door_wood_knock`, `music`).
- `REQ-EVL-02`: `mimir-eval` MUST feed real PCM audio streams through the exact production crate pipeline (`StreamingResampler` → `VadDetector` → `SpeechSegmentPipeline` → `SttCoordinator` → `SpeechGuard` → `ContextEngine` → `SlidingWindowBrain` → `SkillRunner`) and emit a versioned machine-readable `EvalReport` JSON + Markdown diff table covering four objective pillars:
  1. **Efficiency & Power**: `silence_cpu_us_per_sec`, `noise_stt_leak_rate`, `idle_timer_wakeups_per_min`, and (in `--profile apple-silicon` mode) `daemon_idle_rss_mb`.
  2. **Content Accuracy & Stability**: `clean_speech_wer`, `noisy_10db_wer`, `onset_first_word_recall`, `noise_hallucination_fph`, and `streaming_normalized_erasure` (partial flicker / rewritten-prefix ratio).
  3. **Speaker & Addressing Fidelity**: `direct_address_f1`, `unmuted_false_interrupt_rate` (hard `0.0%`), and `bleed_rejection_rate` (`-22 dB` far-field bleed).
  4. **Context, Distillation & Privacy**: `context_topic_entity_recall`, `skill_routing_accuracy`, and `guard_redaction_recall` (`100%` redaction / `0%` benign false positives).
- `REQ-EVL-03`: `mimir-eval verify-repeatability` MUST execute back-to-back runs against the cached corpus and fail if deterministic accuracy/recall/leak/erasure metrics drift (`> 0.1%` delta) before writing or updating a baseline snapshot (`eval/baselines/v1_0_mvp_baseline.json`).
- `REQ-EVL-04`: `mimir-eval compare --baseline <json>` MUST support explicit regression thresholds (`--require-silence-cpu-drop-pct`, `--require-onset-recall`, `--max-noise-stt-leak`, `--max-erasure-ratio`) and exit non-zero on any regression so WOPR `build-heavy` sandboxes and CI enforce quality and power targets automatically in their `verify_cmd`.
- `REQ-EVL-05` *(v1.1 — Dual-Horizon Brain Evaluation & Live Iteration Watcher)*: `mimir-eval` MUST provide `brain-watch`, `brain-sweep`, and `export-dialogue` subcommands exercising `SlidingWindowBrain` turn-by-turn against annotated multi-horizon dialogue fixtures (`eval/dialogues/*.toml`) across configurable strategies (`S0-heuristic`, `S2-ollama`, `S3-hybrid`, `S4-gemini`) and runtime tuning flags (`--word-thr`, `--dwell-secs`, `--confirmations`, `--drift-pct`). Every run computes coupled dual-horizon metrics (`tangent_immunity_rate`, `theme_accuracy_rate`, `theme_window_diff`, `theme_shift_latency_turns`, `short_term_recall`, `mean_verbatim_copy_ratio`, `p50_latency_ms`, `p95_latency_ms`, `llm_calls`, `composite_score`) and can emit an interactive side-by-side HTML iteration trace report (`--html`).

---

## 3. Four-Pillar Scorecard & `v1.1` Acceptance Thresholds

| Pillar | Metric ID | Definition | `v1.1` Gate vs. `v1.0` Baseline |
|---|---|---|---|
| **1. Efficiency & Power** | `silence_cpu_us_per_sec` | User+sys CPU µs (`getrusage`) per 1 s of silent/room-tone audio | **`>= 75%` reduction** (`W1` track gate: `>= 70%`) |
| | `noise_stt_leak_rate` | `%` of ESC-50 non-speech noise clips reaching Stage 3 full STT | **`<= 5%`** (`0%` typing/clicks/HVAC) |
| | `idle_timer_wakeups_per_min` | Async task wakeups during 60 s steady silence | **`0` wakeups/min** |
| | `daemon_idle_rss_mb` | Resident memory with HUD closed (`--profile apple-silicon`) | **`< 20 MB`** (`0` WebKit processes) |
| **2. Content & Stability** | `clean_speech_wer` / `noisy_10db_wer` | Normalized word-level Levenshtein error rate | **No regression** (`<= baseline + 0.5%`) |
| | `onset_first_word_recall` | `%` of utterances preserving the initial spoken word (e.g., `"Mimir"`) | **`>= 98%`** |
| | `noise_hallucination_fph` | Spurious `TranscriptEvent::Final` emissions per hour of ESC-50 noise | **`0.0`** |
| | `streaming_normalized_erasure` | Rewritten prefix token ratio across `TranscriptEvent::Partial` updates | **`<= baseline`** (reduced by `LocalAgreement-2`) |
| **3. Speaker & Addressing** | `direct_address_f1` | F1 classifying `DirectToMimir` across solo, muted-aside, wake-word | **`>= baseline`** (`>= 0.92`) |
| | `unmuted_false_interrupt_rate` | Actions/prompts triggered during `InMeetingUnmuted` meeting speech | **Hard `0.0%`** |
| | `bleed_rejection_rate` | `%` of `-22 dB` attenuated speaker-bleed clips ignored | **`>= 95%`** |
| **4. Context & Privacy** | `context_topic_entity_recall` | Recall of ground-truth topics & entities in `AdhdContextReel` / warm window | **`>= baseline`** |
| | `skill_routing_accuracy` | Exact match rate on verbal skill dispatch (`show-me`, `remember-note`, `scout`) | **`100%`** |
| | `guard_redaction_recall` | Spoken PIN / API-key / card redaction recall (`0` leaks / `0` benign false positives) | **Hard `100%` / `0%`** |

---

## 4. Two-Mode Execution (WOPR Linux CI vs. Local Apple Silicon)

- **WOPR Linux CI Mode (Default)**: Uses the cached `/tmp/mimir-eval-corpus` WAVs + lightweight CPU ONNX / deterministic replay STT profiles so all `wopr-build-heavy` sandboxes run identically with zero GPU or macOS dependency.
- **Apple Silicon Hardware Mode (`--profile apple-silicon`)**: Runs the identical `EvalReport` schema on macOS with CoreML/ANE Stage-2 gating, Parakeet TDT / Metal Whisper Stage-3 STT, and live `mimird` RSS / WebKit process counts.
