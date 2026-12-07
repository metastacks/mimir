# Mimir v1.1 Comparison — Four-Pillar Eval Scorecard (Wave-2 Integration)

Produced by **Track W6** (`SPEC-12`, `AC-059`) on the merged `v1.1` integration
branch after the `mimird`/`mimir` split wiring. Every metric below is measured
by `mimir-eval` driving the exact production crate pipeline
(`StreamingResampler` → `EnergySpectralVad` → `SpeechSegmentPipeline` →
`SttCoordinator` → `SpeechGuard` → `ContextEngine` → `SlidingWindowBrain` →
`SkillRunner`) over the pinned public corpus with the deterministic replay STT
profile (`SPEC-12` §4, WOPR Linux CI mode).

- **Generator**: mimir-eval 0.1.0
- **Profile**: `wopr-linux-ci`
- **Corpus**: `mimir-eval-corpus-v1` — 19 files, 15.1 MiB on disk, digest `933b5659be06f630`
- **Baseline**: `eval/baselines/v1_0_mvp_baseline_fixed_harness.json` (fixed-harness v1.0 MVP baseline)
- **Environment**: WOPR OpenShell `build-heavy` Linux sandbox (aarch64-apple-darwin parity path), 2026-12-07
- **Command**:
  `cargo run --release -p mimir-eval -- compare --corpus /tmp/mimir-eval-corpus --baseline eval/baselines/v1_0_mvp_baseline_fixed_harness.json --require-silence-cpu-drop-pct 50 --require-onset-recall 0.98 --max-noise-stt-leak 0.05`

## Verdict

**PASS — no regressions vs baseline; all v1.1 gates satisfied.**

- `silence_cpu_us_per_sec` drop: **56.5%** (71.1333 → 30.95; required ≥ 50%, i.e. ≤ 35.56665)
- `onset_first_word_recall`: **1.0** (required ≥ 0.98)
- `noise_stt_leak_rate`: **0.0** (required ≤ 0.05)

## Pillar 1 — Efficiency & Power

| Metric | v1.0 Baseline | v1.1 Current | Gate | Result |
|---|---|---|---|---|
| `silence_cpu_us_per_sec` | 71.1333 | **30.95** | ≥ 50% drop (≤ 35.56665) | ✅ 56.5% drop |
| `noise_stt_leak_rate` | 0.3333 | **0** | ≤ 0.05 | ✅ |
| `idle_timer_wakeups_per_min` | 0 | 0 | 0 | ✅ |
| `daemon_idle_rss_mb` | null | n/a (Linux CI profile) | < 20 MB (`apple-silicon` profile only) | ⏭ macOS build check |

## Pillar 2 — Content Accuracy & Stability

| Metric | v1.0 Baseline | v1.1 Current | Gate | Result |
|---|---|---|---|---|
| `clean_speech_wer` | 0 | **0** | no regression | ✅ |
| `noisy_10db_wer` | 0.25 | **0.25** | no regression | ✅ |
| `onset_first_word_recall` | 1 | **1** | ≥ 0.98 | ✅ |
| `noise_hallucination_fph` | 480 | **0** | 0.0 | ✅ |
| `streaming_normalized_erasure` | 0.25 | **0.0606** | ≤ baseline (LocalAgreement-2) | ✅ |

## Pillar 3 — Speaker & Addressing Fidelity

| Metric | v1.0 Baseline | v1.1 Current | Gate | Result |
|---|---|---|---|---|
| `direct_address_f1` | 0.8696 | **0.8696** | ≥ baseline | ✅ |
| `unmuted_false_interrupt_rate` | 0.125 | **0.125** | no regression | ✅ |
| `bleed_rejection_rate` | 0.6667 | **0.6667** | ≥ baseline | ✅ |

## Pillar 4 — Context, Distillation & Privacy

| Metric | v1.0 Baseline | v1.1 Current | Gate | Result |
|---|---|---|---|---|
| `context_topic_entity_recall` | 1 | **1** | ≥ baseline | ✅ |
| `skill_routing_accuracy` | 1 | **1** | 100% | ✅ |
| `guard_redaction_recall` | 1 | **1** | hard 100% | ✅ |
| `guard_benign_false_positive_rate` | 0 | **0** | hard 0% | ✅ |

## Raw Comparison Output

```text
==> Verifying pinned corpus at /tmp/mimir-eval-corpus
    19 files, digest 933b5659be06f630…
==> Running fresh eval for comparison…
==> Regression comparison vs eval/baselines/v1_0_mvp_baseline_fixed_harness.json:
    [ok] noise_stt_leak_rate (baseline 0.3333, current 0)
    [ok] clean_speech_wer (baseline 0, current 0)
    [ok] noisy_10db_wer (baseline 0.25, current 0.25)
    [ok] noise_hallucination_fph (baseline 480, current 0)
    [ok] streaming_normalized_erasure (baseline 0.25, current 0.0606)
    [ok] unmuted_false_interrupt_rate (baseline 0.125, current 0.125)
    [ok] guard_benign_false_positive_rate (baseline 0, current 0)
    [ok] onset_first_word_recall (baseline 1, current 1)
    [ok] direct_address_f1 (baseline 0.8696, current 0.8696)
    [ok] bleed_rejection_rate (baseline 0.6667, current 0.6667)
    [ok] context_topic_entity_recall (baseline 1, current 1)
    [ok] skill_routing_accuracy (baseline 1, current 1)
    [ok] guard_redaction_recall (baseline 1, current 1)
    [ok] silence_cpu_us_per_sec drop 50% (baseline 71.1333, current 30.95, target ≤ 35.56665)
    [ok] onset_first_word_recall ≥ 0.98 (current 1)
    [ok] noise_stt_leak_rate ≤ 0.05 (current 0)
==> [PASS] No regressions vs baseline.
```

## Accompanying Wave-2 Wiring Verification (`AC-059`)

Run on the same tree, same sandbox:

- `./scripts/wopr-verify.sh` — **exit 0** (workspace tests, `clippy -D warnings`,
  5-gate harness, `mimir --headless-check`).
- `mimir-harness` Gates 1–5 — **PASS** (13 specs, 78 REQs, 54 ACs; 6 scenario
  replays incl. `06_v1_1_running_interpretation.yaml`; Gate 2 now enforces the
  `mimir-daemon` zero-UI linkage invariant and `mimir-ipc` portability).
- `cargo build --release -p mimir-app -p mimir-daemon` — both bundle
  executables build (`Contents/MacOS/mimir` + `Contents/MacOS/mimird`).

Silence-CPU context: the pre-wiring merged-wave tree measured 32.5167 µs/s
(54.3% drop); after the split wiring the daemon's parked idle consumer
(`AudioWakeNotify` quantum, zero product work while the HUD is closed) brings
it to **30.95 µs/s (56.5% drop)** against the fixed-harness v1.0 baseline of
71.1333 µs/s.
