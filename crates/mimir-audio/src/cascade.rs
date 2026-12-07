//! 4-Stage low-power earshot cascade public surface (`REQ-AUD-06`, `REQ-AUD-07`,
//! `AC-052`, `AC-053`, `SPEC-12`).
//!
//! Stage 0 lives inside [`crate::StreamingResampler`]: a pre-resampler
//! integer/SIMD mean-square noise-floor gate (`< -42 dBFS`) that skips all
//! `rubato` decimation work during room silence while continuously
//! overwriting a 3-second raw-rate circular pre-roll ring; on voice onset the
//! backlog is retroactively resampled in order so the emitted 16 kHz stream
//! stays byte-identical to an ungated resampler.
//!
//! Stage 1 lives inside [`crate::SpeechSegmentPipeline`]: the pure-Rust
//! L1-cache `earshot` micro-VAD (no_std, 256-sample / 16 ms frames) plus a
//! conservative RMS failsafe withhold the stateful segmenter VAD, the pre-roll
//! ring, and all bus event emission until voice-like energy sustains
//! `>= 120 ms`, then fire an [`AudioWakeNotify`] edge wakeup and replay the
//! withheld frames losslessly.

use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Edge wakeup handle fired by Stage 1 when voice-like energy sustains
/// `>= 120 ms` (`REQ-AUD-07`). Idle workers `await` this instead of polling
/// the audio pipeline every 64 ms; with no listener attached it is a no-op and
/// never touches the event bus (so steady-silence wakeup accounting stays at
/// exactly `0` events).
pub type AudioWakeNotify = Arc<tokio::sync::Notify>;

/// Stage-0 pre-resampler noise floor in dBFS (`REQ-AUD-06`: `< -42 dBFS`).
pub const STAGE0_NOISE_FLOOR_DBFS: f32 = -42.0;
/// Stage-0 gate threshold as mean-square energy: `(10^(-42/20))^2`, rounded
/// to the nearest `f32`.
pub const STAGE0_NOISE_FLOOR_MEAN_SQ: f32 = 6.309_574e-5;
/// Raw-rate circular pre-roll ring length in seconds (`REQ-AUD-06`: 3 s).
pub const STAGE0_PRE_ROLL_SECS: usize = 3;
/// Head-room (in samples) before the pre-roll ring's dead prefix is compacted
/// back to the front, and the extra capacity pre-allocated for it: the ring's
/// physical length peaks at `cap + STAGE0_RING_COMPACT_THRESHOLD` just before
/// compaction, so pre-allocating `cap + STAGE0_RING_COMPACT_THRESHOLD` keeps
/// the steady-silence path free of reallocation while compaction itself stays
/// an in-place `memmove` (amortized once per `threshold / chunk` chunks).
pub const STAGE0_RING_COMPACT_THRESHOLD: usize = 65_536;

/// Stage-1 sustained-voice wakeup threshold in 16 ms earshot halves
/// (`REQ-AUD-07`: `>= 120 ms` sustained voice activity).
pub const STAGE1_WAKE_SUSTAINED_MS: u32 = 120;
/// Stage-1 earshot frame size in samples (`REQ-AUD-07`: 256-sample `16 ms`).
pub const STAGE1_EARSHOT_FRAME_SAMPLES: usize = 256;
/// Stage-1 sustained-voice wakeup threshold in consecutive earshot halves.
pub const STAGE1_WAKE_SUSTAINED_HALVES: u32 = STAGE1_WAKE_SUSTAINED_MS / 16;
/// Conservative energy failsafe: sustained frame RMS at or above the segmenter
/// VAD's own hard voiced gate (0.012 = ~-38 dBFS) also wakes the cascade. This
/// is deliberately one frame short of the segmenter's 5-consecutive-voiced
/// start rule, so loud sustained audio (e.g. the harness' synthetic sine
/// fixtures) wakes the cascade strictly before any segment can start and the
/// frame diet stays identical to v1.0.
pub const STAGE1_ENERGY_WAKE_RMS: f32 = 0.012;
/// Stage-1 energy failsafe wakeup threshold in consecutive 32 ms frames.
pub const STAGE1_ENERGY_WAKE_FRAMES: u32 = 4;
/// Re-arm Stage 1 (fall back asleep) after this much unvoiced, sub-failsafe
/// quiet with no active utterance.
pub const STAGE1_SLEEP_AFTER_MS: u32 = 2_000;
/// Maximum withheld-frame backlog (12 s) — covers inter-unit carrier gaps so
/// replay never drops audio in practice; drop-oldest with telemetry otherwise.
pub const STAGE1_BACKLOG_SECS: usize = 12;
/// Stage-1 withheld-frame backlog capacity in 512-sample frames.
pub const STAGE1_BACKLOG_CAP_FRAMES: usize = STAGE1_BACKLOG_SECS * 16_000 / 512;

/// Stage-0 cascade counters (`SPEC-12`). Exposed via
/// [`crate::StreamingResampler::stage0_telemetry`]; deliberately *not* emitted
/// as bus events so steady-silence wakeup accounting stays `0`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage0CascadeCounters {
    /// Raw capture chunks fully bypassing the resampler (sub-`-42 dBFS`).
    pub gated_chunks: u64,
    /// Times the pre-roll ring was retroactively flushed through the decimator
    /// (voice onsets + end-of-unit discontinuity flushes).
    pub ring_flushes: u64,
    /// Oldest raw samples dropped from the 3 s ring after sustained silence.
    pub ring_dropped_samples: u64,
    /// Raw samples resampled through the fast path (passed the gate).
    pub passed_samples: u64,
}

/// Stage-1 cascade counters (`SPEC-12`). Exposed via
/// [`crate::SpeechSegmentPipeline::stage1_telemetry`]; deliberately *not*
/// emitted as bus events so steady-silence wakeup accounting stays `0`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage1CascadeCounters {
    /// Asleep -> awake transitions (idle worker edge wakeups fired).
    pub wakeups: u64,
    /// Wakeups attributed to sustained `earshot` voice activity.
    pub wakeups_earshot: u64,
    /// Wakeups attributed to the conservative sustained-energy failsafe.
    pub wakeups_energy: u64,
    /// 512-sample frames withheld while asleep (replayed losslessly on wake).
    pub frames_withheld: u64,
    /// Oldest frames dropped after the 12 s backlog cap was exceeded.
    pub backlog_dropped_frames: u64,
    /// Awake -> asleep re-arm transitions after sustained quiet.
    pub sleep_transitions: u64,
}

/// Combined per-stage cascade telemetry (`REQ-AUD-07`, `SPEC-12`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AudioCascadeTelemetry {
    pub stage0: Stage0CascadeCounters,
    pub stage1: Stage1CascadeCounters,
}
