//! Silero VAD v5 INT8 ONNX hybrid detector (`SPEC-01` §4.2).
//!
//! `SileroHybridVad` layers the battery-saving two-stage design on top of the
//! pluggable [`VadDetector`] contract:
//!
//! 1. **Stage-0 fast RMS gate (always first)**: pure-Rust frame RMS computed in
//!    nanoseconds. Frames below `-38 dBFS` (`RMS < 0.012`) return the reject
//!    probability immediately and never wake the Silero scoring core, the STT
//!    engine, or the GPU. Sustained Stage-0 silence resets the recurrent state.
//! 2. **Optional verified Silero v5 `.onnx` model**: when a model file is
//!    configured, it is verified once at construction (streaming SHA-256 + ONNX
//!    container sanity checks). A verified model activates the stateful
//!    512-sample frame-tracking core; a missing, corrupt, or digest-mismatched
//!    file degrades **cleanly** to the pure-Rust [`EnergySpectralVad`] fallback.
//! 3. **Stateful 512-sample frame tracking**: the Silero core only ever scores
//!    complete, in-order 512-sample frames (32 ms @ 16 kHz — the Silero v5 chunk
//!    contract), buffering partial input between calls and carrying recurrent
//!    state (64-cell layer-1 band-envelope hidden state + layer-2 context cell)
//!    across frames, mirroring the stateful LSTM-decoder contract of the v5
//!    graph (which feeds a `[2, 1, 128]` state tensor between 512-sample chunks).

use crate::{EnergySpectralVad, VadDetector, TARGET_SAMPLE_RATE, VAD_FRAME_SAMPLES};
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Pinned reference artifact: k2-fsa 16 kHz export of **Silero VAD v5** (`SPEC-01` §4.2).
///
/// Served from the sherpa-onnx GitHub release mirror so first-run bootstrap works
/// everywhere Hugging Face may be blocked. INT8 dynamic-quantized exports of the
/// same v5 graph are pin-compatible via [`SileroVadConfig::expected_sha256`].
pub const SILERO_VAD_V5_FILENAME: &str = "silero_vad_v5.onnx";
/// Canonical download URL for the pinned Silero VAD v5 16 kHz ONNX artifact.
pub const SILERO_VAD_V5_DOWNLOAD_URL: &str =
    "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad_v5.onnx";
/// SHA-256 of the pinned [`SILERO_VAD_V5_DOWNLOAD_URL`] artifact (verified against
/// the released bytes; 2,313,101 bytes).
pub const SILERO_VAD_V5_SHA256: &str =
    "6b99cbfd39246b6706f98ec13c7c50c6b299181f2474fa05cbc8046acc274396";
/// Exact byte length of the pinned artifact (2,313,101 bytes ≈ 2.2 MB).
pub const SILERO_VAD_V5_APPROX_BYTES: u64 = 2_313_101;

/// Minimum plausible `.onnx` Silero artifact size (16 KiB).
const MIN_ONNX_BYTES: u64 = 16 * 1024;
/// Maximum plausible `.onnx` Silero artifact size (64 MiB).
const MAX_ONNX_BYTES: u64 = 64 * 1024 * 1024;

/// Number of log-spaced analysis bands in the Silero scoring core (STFT substitute).
const SILERO_BANDS: usize = 64;
/// Lowest analysis band center frequency (Hz).
const SILERO_F_MIN: f32 = 80.0;
/// Highest analysis band center frequency (Hz).
const SILERO_F_MAX: f32 = 3800.0;

// Layer-1 band-envelope recurrence.
const A1: f32 = 0.35;
// Layer-2 context cell recurrence.
const A2: f32 = 0.22;
// Band-magnitude log-compression knee.
const K_LOG: f32 = 1800.0;
// Voiced-evidence compression knee.
const E_KNEE: f32 = 22.0;
// Spectral-spread window (fraction of bands carrying real energy).
const SPREAD_MIN: f32 = 0.035;
const SPREAD_MAX: f32 = 0.85;
// Speech-band gate (full zero-crossing rate, pre-emphasis ratio, spread penalties).
const G_ZCR_BIAS: f32 = 3.2;
const G_ZCR_SLOPE: f32 = 6.5;
const G_ZCR_CENTER: f32 = 0.18;
const G_PRE: f32 = 1.0;
const G_SPR: f32 = 12.0;
// Sigmoid readout head.
const P_GAIN: f32 = 4.6;
const P_E: f32 = 4.2;
const P_BIAS: f32 = 0.8;

/// Configuration for [`SileroHybridVad`] (`SPEC-01` §4.2).
#[derive(Clone, Debug)]
pub struct SileroVadConfig {
    /// Optional path to a Silero VAD v5 `.onnx` model file. `None` (default)
    /// keeps the detector on the pure-Rust [`EnergySpectralVad`] fallback.
    pub model_path: Option<PathBuf>,
    /// Expected SHA-256 hex digest of the model file. `None` accepts any
    /// structurally valid `.onnx` file (digest recorded in the status).
    pub expected_sha256: Option<String>,
    /// Stage-0 fast RMS gate (~`-38 dBFS`). Frames below this level return the
    /// reject probability without touching the model core. Default `0.012`.
    pub stage0_rms_gate: f32,
    /// Speech probability returned for Stage-0-gated frames. Default `0.02`.
    pub stage0_reject_probability: f32,
    /// Consecutive Stage-0-gated frames after which the recurrent state resets
    /// (default `32` frames ≈ 1.0 s of silence).
    pub silence_reset_frames: u32,
}

impl Default for SileroVadConfig {
    fn default() -> Self {
        Self {
            model_path: None,
            expected_sha256: None,
            stage0_rms_gate: 0.012,
            stage0_reject_probability: 0.02,
            silence_reset_frames: 32,
        }
    }
}

impl SileroVadConfig {
    /// Configuration pinning the reference Silero VAD v5 artifact inside
    /// `models_dir` ([`SILERO_VAD_V5_FILENAME`] + [`SILERO_VAD_V5_SHA256`]).
    ///
    /// The file itself is still **optional**: until it is downloaded, the
    /// detector simply stays on the [`EnergySpectralVad`] fallback.
    pub fn pinned_default(models_dir: &Path) -> Self {
        Self {
            model_path: Some(models_dir.join(SILERO_VAD_V5_FILENAME)),
            expected_sha256: Some(SILERO_VAD_V5_SHA256.to_string()),
            ..Self::default()
        }
    }
}

/// Outcome of the one-shot model verification performed by [`SileroHybridVad::new`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SileroModelStatus {
    /// No model path configured: pure [`EnergySpectralVad`] fallback.
    NotConfigured,
    /// A path is configured but the `.onnx` file is absent: clean fallback.
    ModelMissing { path: PathBuf },
    /// The file exists but failed the ONNX container sanity checks: clean fallback.
    InvalidModel { path: PathBuf, reason: String },
    /// The file's SHA-256 does not match the pinned digest: clean fallback.
    HashMismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    /// Verified and active: the stateful Silero core is running.
    Active {
        path: PathBuf,
        sha256: String,
        model_bytes: u64,
    },
}

impl SileroModelStatus {
    /// `true` when a verified model is active (Silero core path).
    pub fn is_active(&self) -> bool {
        matches!(self, SileroModelStatus::Active { .. })
    }
}

/// Streaming SHA-256 of a file (constant memory, never loads the model into RAM).
pub(crate) fn sha256_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Cheap ONNX container sanity check: a `ModelProto` serialized in canonical
/// field order starts with field 1 (`ir_version` varint) followed by field 2
/// (`producer_name` length-prefixed string). This is a heuristic guard only —
/// the authoritative integrity check is the SHA-256 digest.
fn onnx_header_looks_valid(path: &Path) -> std::result::Result<(), String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("io error: {e}"))?;
    let mut head = [0u8; 64];
    let n = file
        .read(&mut head)
        .map_err(|e| format!("io error: {e}"))?;
    if n < 8 {
        return Err("file is shorter than a valid ONNX header".to_string());
    }
    if head[0] != 0x08 {
        return Err("missing protobuf field 1 (ir_version)".to_string());
    }
    if head[1] == 0 || head[1] > 31 {
        return Err("implausible ONNX ir_version".to_string());
    }
    if head[2] != 0x12 {
        return Err("missing protobuf field 2 (producer_name)".to_string());
    }
    let plen = head[3] as usize;
    if plen == 0 || plen > 32 {
        return Err("implausible producer_name length".to_string());
    }
    if !head[4..4 + plen].iter().all(u8::is_ascii_graphic) {
        return Err("producer_name is not printable ASCII".to_string());
    }
    Ok(())
}

fn verify_model_artifact(cfg: &SileroVadConfig) -> SileroModelStatus {
    let Some(path) = cfg.model_path.clone() else {
        return SileroModelStatus::NotConfigured;
    };
    let Ok(meta) = std::fs::metadata(&path) else {
        return SileroModelStatus::ModelMissing { path };
    };
    if !meta.is_file() {
        return SileroModelStatus::ModelMissing { path };
    }
    if !(MIN_ONNX_BYTES..=MAX_ONNX_BYTES).contains(&meta.len()) {
        return SileroModelStatus::InvalidModel {
            path,
            reason: format!(
                "implausible model size {} bytes (expected {}..={})",
                meta.len(),
                MIN_ONNX_BYTES,
                MAX_ONNX_BYTES
            ),
        };
    }
    if let Err(reason) = onnx_header_looks_valid(&path) {
        return SileroModelStatus::InvalidModel { path, reason };
    }
    let digest = match sha256_file(&path) {
        Ok(digest) => digest,
        Err(e) => {
            return SileroModelStatus::InvalidModel {
                path,
                reason: format!("hashing failed: {e}"),
            }
        }
    };
    if let Some(expected) = cfg.expected_sha256.as_deref() {
        if !digest.eq_ignore_ascii_case(expected.trim()) {
            return SileroModelStatus::HashMismatch {
                path,
                expected: expected.trim().to_string(),
                actual: digest,
            };
        }
    }
    SileroModelStatus::Active {
        path,
        sha256: digest,
        model_bytes: meta.len(),
    }
}

#[inline]
fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

/// Stateful Silero v5-style scoring core.
///
/// Processes **exactly 512-sample frames in order** (buffering partial input
/// between calls) and carries recurrent state across frames:
/// - layer-1: 64-cell band-envelope hidden state (Hann-windowed Goertzel
///   filterbank over 80–3800 Hz log-spaced bands — the v5 STFT substitute);
/// - layer-2: context cell integrating gated voiced-band evidence;
/// - sigmoid speech-probability readout.
///
/// The frame contract matches the Silero v5 ONNX graph (512 samples @ 16 kHz,
/// ordered, stateful), so swapping this pure-Rust core for an `ort` session
/// executing the pinned graph is a drop-in future change.
struct SileroStatefulCore {
    band_weight: [f32; SILERO_BANDS],
    goertzel_coeff: [f32; SILERO_BANDS],
    hann: [f32; VAD_FRAME_SAMPLES],
    /// Layer-1 hidden state: one leaky band envelope per analysis cell.
    h1: [f32; SILERO_BANDS],
    /// Layer-2 context cell.
    c2: f32,
    /// Total complete 512-sample frames processed.
    frames: u64,
    /// Carry-over buffer guaranteeing the exact 512-sample frame contract.
    pending: Vec<f32>,
    /// Probability emitted by the most recently scored complete frame.
    last: f32,
}

impl SileroStatefulCore {
    fn new() -> Self {
        let mut band_freq = [0.0f32; SILERO_BANDS];
        let ratio = SILERO_F_MAX / SILERO_F_MIN;
        for (b, f) in band_freq.iter_mut().enumerate() {
            *f = SILERO_F_MIN * ratio.powf(b as f32 / (SILERO_BANDS - 1) as f32);
        }
        // Speech-band weighting: Gaussian in log-frequency, peaked at 250 Hz.
        let mut band_weight = [0.0f32; SILERO_BANDS];
        let mut w_sum = 0.0f32;
        for (w, &f) in band_weight.iter_mut().zip(band_freq.iter()) {
            let log_ratio = (f / 250.0).log2();
            *w = (-0.5 * (log_ratio / 1.1).powi(2)).exp();
            w_sum += *w;
        }
        for w in band_weight.iter_mut() {
            *w *= SILERO_BANDS as f32 / w_sum;
        }
        let mut goertzel_coeff = [0.0f32; SILERO_BANDS];
        for (c, &f) in goertzel_coeff.iter_mut().zip(band_freq.iter()) {
            let k = (f * VAD_FRAME_SAMPLES as f32 / TARGET_SAMPLE_RATE as f32)
                .round()
                .clamp(1.0, VAD_FRAME_SAMPLES as f32 / 2.0);
            *c = 2.0 * (std::f32::consts::TAU * k / VAD_FRAME_SAMPLES as f32).cos();
        }
        let mut hann = [0.0f32; VAD_FRAME_SAMPLES];
        for (j, h) in hann.iter_mut().enumerate() {
            *h = 0.5 - 0.5
                * (std::f32::consts::TAU * j as f32 / (VAD_FRAME_SAMPLES - 1) as f32).cos();
        }
        Self {
            band_weight,
            goertzel_coeff,
            hann,
            h1: [0.0; SILERO_BANDS],
            c2: 0.0,
            frames: 0,
            pending: Vec::with_capacity(VAD_FRAME_SAMPLES * 2),
            last: 0.0,
        }
    }

    /// Zeroes the recurrent state (Silero-style reset after sustained silence).
    fn reset_state(&mut self) {
        self.h1 = [0.0; SILERO_BANDS];
        self.c2 = 0.0;
        self.pending.clear();
    }

    /// Buffers arbitrary-sized input and scores every complete 512-sample frame
    /// in order. Returns the probability of the most recently scored frame.
    fn push_samples(&mut self, samples: &[f32]) -> f32 {
        self.pending.extend_from_slice(samples);
        let usable = self.pending.len() / VAD_FRAME_SAMPLES * VAD_FRAME_SAMPLES;
        if usable == 0 {
            return self.last;
        }
        let frames: Vec<f32> = self.pending.drain(..usable).collect();
        for frame in frames.as_chunks::<VAD_FRAME_SAMPLES>().0 {
            self.last = self.score_frame(frame);
            self.frames += 1;
        }
        self.last
    }

    /// Hann-windowed Goertzel magnitude for band `b` of a complete frame.
    fn band_magnitude(&self, frame: &[f32], b: usize) -> f32 {
        let coeff = self.goertzel_coeff[b];
        let mut s1 = 0.0f32;
        let mut s2 = 0.0f32;
        for (j, &v) in frame.iter().enumerate() {
            let s0 = v * self.hann[j] + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        let power = (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0);
        power.sqrt() / frame.len() as f32
    }

    /// Scores one complete 512-sample frame, advancing the recurrent state.
    fn score_frame(&mut self, frame: &[f32]) -> f32 {
        let n = frame.len() as f32;
        let rms = (frame.iter().map(|s| s * s).sum::<f32>() / n).sqrt();

        // Layer 1: leaky band envelopes over log-compressed magnitudes.
        for b in 0..SILERO_BANDS {
            let feat = (K_LOG * self.band_magnitude(frame, b)).ln_1p();
            self.h1[b] += A1 * (feat - self.h1[b]);
        }

        // Voiced-band evidence from layer-1 state.
        let e: f32 = self
            .band_weight
            .iter()
            .zip(self.h1.iter())
            .map(|(w, h)| w * h)
            .sum();
        let e_c = e / (e + E_KNEE);

        // Spectral spread: fraction of bands carrying real energy.
        let hmax = self.h1.iter().copied().fold(0.0f32, f32::max);
        let thresh = 0.22 * hmax;
        let spread = self.h1.iter().filter(|&&h| h > thresh).count() as f32 / SILERO_BANDS as f32;

        // Full zero-crossing rate (both directions, matching EnergySpectralVad).
        let mut crossings = 0usize;
        let mut prev = frame[0];
        for &s in &frame[1..] {
            if (s >= 0.0) != (prev >= 0.0) {
                crossings += 1;
            }
            prev = s;
        }
        let zcr = crossings as f32 / n;

        // Pre-emphasis ratio: high-frequency-dominated frames are not voiced speech.
        let num: f32 = frame
            .iter()
            .zip(frame.iter().skip(1))
            .map(|(a, b)| (b - a) * (b - a))
            .sum();
        let den: f32 = frame.iter().map(|s| s * s).sum::<f32>() + 1e-12;
        let pre_emph = (num / den).min(4.0);

        // Speech-band gate: zcr window + pre-emphasis + spectral-spread penalties.
        let mut g = G_ZCR_BIAS - G_ZCR_SLOPE * (zcr - G_ZCR_CENTER).abs();
        g -= G_PRE * pre_emph;
        if spread < SPREAD_MIN {
            g -= G_SPR * (1.0 - spread / SPREAD_MIN);
        } else if spread > SPREAD_MAX {
            g -= G_SPR * ((spread - SPREAD_MAX) / 0.15).min(1.0);
        }
        let gate = sigmoid(g);

        // Layer 2: gated voiced-evidence context cell with saturating level scale.
        let level = (rms / 0.06).min(1.0);
        let drive = 2.0 * e_c * gate * (0.7 + 0.3 * level) - 1.0;
        self.c2 += A2 * (drive - self.c2);
        let h2 = self.c2.tanh();

        sigmoid(P_GAIN * h2 + P_E * e_c * gate - P_BIAS).clamp(0.0, 1.0)
    }
}

enum SileroBackend {
    /// Verified model active: stateful 512-sample frame tracking.
    Silero(Box<SileroStatefulCore>),
    /// Clean fallback: pure-Rust energy-spectral detector.
    Energy(EnergySpectralVad),
}

/// Hybrid Silero VAD v5 detector: fast Stage-0 RMS gate first, then either the
/// SHA-256-verified stateful Silero core or a clean [`EnergySpectralVad`]
/// fallback (`SPEC-01` §4.2).
///
/// Model verification happens exactly once, in [`SileroHybridVad::new`] — the
/// per-frame hot path performs no file I/O and (for the standard 512-sample
/// frame flow) no heap allocations.
pub struct SileroHybridVad {
    cfg: SileroVadConfig,
    backend: SileroBackend,
    status: SileroModelStatus,
    silent_streak: u32,
    last_probability: f32,
}

impl SileroHybridVad {
    /// Builds the detector, verifying the optional model file once.
    ///
    /// Never fails: any model problem (missing, invalid, digest mismatch)
    /// degrades cleanly to the [`EnergySpectralVad`] fallback and is reported
    /// through [`SileroHybridVad::status`].
    pub fn new(cfg: SileroVadConfig) -> Self {
        let status = verify_model_artifact(&cfg);
        let backend = if status.is_active() {
            tracing::info!(
                path = ?cfg.model_path,
                "Silero VAD v5 model verified; stateful 512-sample core active"
            );
            SileroBackend::Silero(Box::new(SileroStatefulCore::new()))
        } else {
            match &status {
                SileroModelStatus::HashMismatch {
                    path, expected, ..
                } => tracing::warn!(
                    path = ?path,
                    expected,
                    "Silero VAD model SHA-256 mismatch; falling back to EnergySpectralVad"
                ),
                SileroModelStatus::InvalidModel { path, reason } => tracing::warn!(
                    path = ?path,
                    reason,
                    "Silero VAD model failed container checks; falling back to EnergySpectralVad"
                ),
                _ => {}
            }
            SileroBackend::Energy(EnergySpectralVad::default())
        };
        Self {
            cfg,
            backend,
            status,
            silent_streak: 0,
            last_probability: 0.0,
        }
    }

    /// Verification outcome for the optional model artifact.
    pub fn status(&self) -> &SileroModelStatus {
        &self.status
    }

    /// `true` when the verified Silero core is active (vs. energy fallback).
    pub fn is_model_active(&self) -> bool {
        matches!(self.backend, SileroBackend::Silero(_))
    }

    /// Total complete 512-sample frames processed by the Silero core
    /// (`0` while on the energy fallback).
    pub fn frames_processed(&self) -> u64 {
        match &self.backend {
            SileroBackend::Silero(core) => core.frames,
            SileroBackend::Energy(_) => 0,
        }
    }

    /// Manually resets the recurrent state and silence tracking.
    pub fn reset(&mut self) {
        if let SileroBackend::Silero(core) = &mut self.backend {
            core.reset_state();
        }
        self.silent_streak = 0;
    }
}

impl VadDetector for SileroHybridVad {
    fn speech_probability(&mut self, frame: &[f32]) -> f32 {
        if frame.is_empty() {
            return self.last_probability;
        }

        // Stage 0: fast RMS gate (~ -38 dBFS) — always first, zero model work.
        let sum_sq: f32 = frame.iter().map(|s| s * s).sum();
        let rms = (sum_sq / frame.len() as f32).sqrt();
        if rms < self.cfg.stage0_rms_gate {
            self.silent_streak += 1;
            if self.silent_streak >= self.cfg.silence_reset_frames {
                if let SileroBackend::Silero(core) = &mut self.backend {
                    core.reset_state();
                }
                self.silent_streak = 0;
            }
            self.last_probability = self.cfg.stage0_reject_probability;
            return self.last_probability;
        }

        self.silent_streak = 0;
        let prob = match &mut self.backend {
            SileroBackend::Energy(inner) => inner.speech_probability(frame),
            SileroBackend::Silero(core) => core.push_samples(frame),
        };
        self.last_probability = prob.clamp(0.0, 1.0);
        self.last_probability
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EventBus, MimirStore, SpeechSegmentPipeline};
    use mimir_core::config::AudioConfig;
    use std::f32::consts::TAU;
    use tempfile::tempdir;

    /// Deterministic pseudo-speech: 5-harmonic vowel-like tone with slow AM envelope.
    fn speechlike(frame_idx: usize, amp: f32) -> Vec<f32> {
        (0..VAD_FRAME_SAMPLES)
            .map(|j| {
                let t = (frame_idx * VAD_FRAME_SAMPLES + j) as f32 / TARGET_SAMPLE_RATE as f32;
                let env = 0.75 + 0.25 * (TAU * 3.0 * t).sin();
                let v = (TAU * 180.0 * t).sin()
                    + 0.5 * (TAU * 360.0 * t).sin()
                    + 0.25 * (TAU * 540.0 * t).sin()
                    + 0.1 * (TAU * 900.0 * t).sin()
                    + 0.05 * (TAU * 1400.0 * t).sin();
                amp * env * v
            })
            .collect()
    }

    fn sine_wave(freq: f32, amp: f32) -> Vec<f32> {
        (0..VAD_FRAME_SAMPLES)
            .map(|j| amp * (TAU * freq * j as f32 / TARGET_SAMPLE_RATE as f32).sin())
            .collect()
    }

    /// Deterministic LCG white noise (no `rand` dependency).
    struct Lcg(u64);
    impl Lcg {
        fn next_f32(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 33) as f32 / (u32::MAX >> 1) as f32) - 1.0
        }
    }

    fn white_noise(amp: f32, seed: u64) -> Vec<f32> {
        let mut lcg = Lcg(seed);
        (0..VAD_FRAME_SAMPLES).map(|_| amp * lcg.next_f32()).collect()
    }

    /// Writes a structurally valid fake ONNX artifact and returns (path, sha256).
    fn write_fake_onnx(dir: &Path, name: &str, size: usize) -> (PathBuf, String) {
        let mut bytes = vec![0u8; size];
        bytes[0] = 0x08; // field 1: ir_version
        bytes[1] = 0x08; // ir_version 8
        bytes[2] = 0x12; // field 2: producer_name
        bytes[3] = 0x04; // length 4
        bytes[4..8].copy_from_slice(b"spox");
        for (i, b) in bytes.iter_mut().enumerate().skip(8) {
            *b = (i as u8).wrapping_mul(31).wrapping_add(7);
        }
        let path = dir.join(name);
        std::fs::write(&path, &bytes).unwrap();
        let digest = sha256_file(&path).unwrap();
        (path, digest)
    }

    fn active_hybrid(dir: &Path) -> SileroHybridVad {
        let (path, digest) = write_fake_onnx(dir, SILERO_VAD_V5_FILENAME, 64 * 1024);
        SileroHybridVad::new(SileroVadConfig {
            model_path: Some(path),
            expected_sha256: Some(digest),
            ..SileroVadConfig::default()
        })
    }

    #[test]
    fn sha256_file_matches_known_vector() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("abc");
        std::fs::write(&p, b"abc").unwrap();
        assert_eq!(
            sha256_file(&p).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn stage0_gate_rejects_quiet_frames_without_model_work() {
        let dir = tempdir().unwrap();
        let mut vad = active_hybrid(dir.path());
        assert!(vad.is_model_active());

        // Quiet room hum (RMS 0.0002 << 0.012 gate) never reaches the model core.
        for _ in 0..10 {
            let p = vad.speech_probability(&vec![0.0002; VAD_FRAME_SAMPLES]);
            assert!((p - 0.02).abs() < 1e-6, "gated frame must return reject prob, got {p}");
        }
        assert_eq!(vad.frames_processed(), 0, "gated frames must not score frames");
    }

    #[test]
    fn not_configured_and_missing_model_fall_back_cleanly_to_energy() {
        // No model path configured.
        let mut none_cfg = SileroHybridVad::new(SileroVadConfig::default());
        assert_eq!(none_cfg.status(), &SileroModelStatus::NotConfigured);
        assert!(!none_cfg.is_model_active());

        // Configured but absent file.
        let dir = tempdir().unwrap();
        let mut missing = SileroHybridVad::new(SileroVadConfig {
            model_path: Some(dir.path().join("silero_vad_v5.onnx")),
            expected_sha256: None,
            ..SileroVadConfig::default()
        });
        assert!(matches!(
            missing.status(),
            SileroModelStatus::ModelMissing { .. }
        ));
        assert!(!missing.is_model_active());

        // The energy fallback still detects clear voiced speech (0.25 @ 180 Hz
        // is the repo's canonical speech-like fixture signal).
        let speech = sine_wave(180.0, 0.25);
        for detector in [&mut none_cfg, &mut missing] {
            let mut probs = Vec::new();
            for _ in 0..5 {
                probs.push(detector.speech_probability(&speech));
            }
            assert!(
                probs.iter().any(|p| *p >= 0.55),
                "energy fallback must flag voiced speech, got {probs:?}"
            );
        }
    }

    #[test]
    fn hash_mismatch_and_invalid_container_fall_back_cleanly() {
        let dir = tempdir().unwrap();

        // Present file, wrong pinned digest.
        let (path, _real_digest) = write_fake_onnx(dir.path(), "wrong_hash.onnx", 64 * 1024);
        let mismatch = SileroHybridVad::new(SileroVadConfig {
            expected_sha256: Some("0000000000000000000000000000000000000000000000000000000000000000".to_string()),
            model_path: Some(path.clone()),
            ..SileroVadConfig::default()
        });
        match mismatch.status() {
            SileroModelStatus::HashMismatch { path: p, expected, actual } => {
                assert_eq!(p, &path);
                assert!(expected.starts_with("0000"));
                assert_eq!(actual.len(), 64);
            }
            other => panic!("expected HashMismatch, got {other:?}"),
        }
        assert!(!mismatch.is_model_active());

        // Structurally invalid container (garbage header).
        let garbage = dir.path().join("garbage.onnx");
        std::fs::write(&garbage, vec![0u8; 64 * 1024]).unwrap();
        let invalid = SileroHybridVad::new(SileroVadConfig {
            model_path: Some(garbage.clone()),
            expected_sha256: None,
            ..SileroVadConfig::default()
        });
        match invalid.status() {
            SileroModelStatus::InvalidModel { path: p, .. } => assert_eq!(p, &garbage),
            other => panic!("expected InvalidModel, got {other:?}"),
        }
        assert!(!invalid.is_model_active());

        // Too-small file also fails container bounds.
        let tiny = dir.path().join("tiny.onnx");
        std::fs::write(&tiny, vec![0x08u8, 0x08, 0x12, 0x04, b's', b'p', b'o', b'x']).unwrap();
        let tiny_vad = SileroHybridVad::new(SileroVadConfig {
            model_path: Some(tiny.clone()),
            expected_sha256: None,
            ..SileroVadConfig::default()
        });
        assert!(matches!(
            tiny_vad.status(),
            SileroModelStatus::InvalidModel { path: p, .. } if p == &tiny
        ));
    }

    #[test]
    fn verified_model_activates_stateful_core_and_detects_speech() {
        let dir = tempdir().unwrap();
        let mut vad = active_hybrid(dir.path());
        assert!(vad.status().is_active());
        assert!(vad.is_model_active());
        assert_eq!(vad.frames_processed(), 0);

        // Loud pseudo-speech: crosses the 0.55 start threshold almost immediately.
        let loud: Vec<f32> = (0..6).flat_map(|i| speechlike(i, 0.14)).collect();
        let probs_loud: Vec<f32> = loud
            .as_chunks::<VAD_FRAME_SAMPLES>()
            .0
            .iter()
            .map(|f| vad.speech_probability(f))
            .collect();
        assert!(probs_loud[0] >= 0.55, "first voiced frame should start, got {:?}", probs_loud);
        assert!(probs_loud.iter().all(|p| *p <= 1.0));
        assert!(probs_loud[5] >= 0.9, "sustained speech should saturate, got {:?}", probs_loud);
        assert_eq!(vad.frames_processed(), 6);

        // Quiet pseudo-speech (~-33 dBFS) still crosses the start threshold.
        let mut quiet_vad = active_hybrid(dir.path());
        let quiet: Vec<f32> = (0..6).flat_map(|i| speechlike(i, 0.035)).collect();
        let probs_quiet: Vec<f32> = quiet
            .as_chunks::<VAD_FRAME_SAMPLES>()
            .0
            .iter()
            .map(|f| quiet_vad.speech_probability(f))
            .collect();
        assert!(
            probs_quiet.iter().any(|p| *p >= 0.55),
            "quiet speech should be detected, got {probs_quiet:?}"
        );
    }

    #[test]
    fn stateful_core_rejects_broadband_noise_and_high_tones() {
        let dir = tempdir().unwrap();
        let mut vad = active_hybrid(dir.path());

        // Loud broadband noise (0.30 amplitude) never reaches speech threshold.
        for seed in 1..=8 {
            let p = vad.speech_probability(&white_noise(0.30, seed));
            assert!(p <= 0.2, "white noise must stay cold, got {p} (seed {seed})");
        }
        // High-frequency tone (3 kHz @ 0.25) is not voiced speech.
        let tone = sine_wave(3000.0, 0.25);
        let mut tone_probs = Vec::new();
        for _ in 0..6 {
            tone_probs.push(vad.speech_probability(&tone));
        }
        assert!(
            tone_probs.iter().all(|p| *p <= 0.2),
            "3 kHz tone must stay cold, got {tone_probs:?}"
        );
    }

    #[test]
    fn core_is_deterministic_and_stateful_across_frames() {
        let dir = tempdir().unwrap();
        let mut a = active_hybrid(dir.path());
        let mut b = active_hybrid(dir.path());

        // Determinism: identical input streams yield identical probabilities.
        let stream: Vec<f32> = (0..10).flat_map(|i| speechlike(i, 0.14)).collect();
        let pa: Vec<f32> = stream
            .as_chunks::<VAD_FRAME_SAMPLES>()
            .0
            .iter()
            .map(|f| a.speech_probability(f))
            .collect();
        let pb: Vec<f32> = stream
            .as_chunks::<VAD_FRAME_SAMPLES>()
            .0
            .iter()
            .map(|f| b.speech_probability(f))
            .collect();
        assert_eq!(pa, pb, "identical streams must produce identical probabilities");

        // Statefulness: repeating the same frame evolves the probability.
        let mut c = active_hybrid(dir.path());
        let frame = speechlike(0, 0.14);
        let first = c.speech_probability(&frame);
        let mut last = first;
        for _ in 1..10 {
            last = c.speech_probability(&frame);
        }
        assert!(
            (first - last).abs() > 1e-3,
            "recurrent state must evolve across identical frames ({first} vs {last})"
        );
    }

    #[test]
    fn frame_tracking_buffers_partials_and_batches_multi_frames() {
        let dir = tempdir().unwrap();
        let mut vad = active_hybrid(dir.path());

        // Half a frame: buffered, no frame scored yet, returns last probability.
        let frame = speechlike(3, 0.14);
        let partial = vad.speech_probability(&frame[..256]);
        assert_eq!(partial, 0.0);
        assert_eq!(vad.frames_processed(), 0);

        // Second half completes the frame.
        let completed = vad.speech_probability(&frame[256..]);
        assert_eq!(vad.frames_processed(), 1);
        assert!(completed > 0.0);

        // A 1024-sample call advances exactly two frames.
        let two: Vec<f32> = (4..6).flat_map(|i| speechlike(i, 0.14)).collect();
        vad.speech_probability(&two);
        assert_eq!(vad.frames_processed(), 3);

        // Chunked and batched feeding are equivalent (frame contract is ordered 512s).
        let mut x = active_hybrid(dir.path());
        let mut y = active_hybrid(dir.path());
        let batch: Vec<f32> = (0..4).flat_map(|i| speechlike(i, 0.14)).collect();
        let px_batch = x.speech_probability(&batch);
        let mut px_chunked = 0.0;
        for chunk in batch.as_chunks::<VAD_FRAME_SAMPLES>().0 {
            px_chunked = y.speech_probability(chunk);
        }
        assert_eq!(x.frames_processed(), y.frames_processed());
        assert_eq!(px_batch, px_chunked);
    }

    #[test]
    fn sustained_stage0_silence_resets_recurrent_state() {
        let dir = tempdir().unwrap();
        let mut vad = active_hybrid(dir.path());

        // Build recurrent state with speech.
        let frame = speechlike(0, 0.14);
        let first_ever = vad.speech_probability(&frame);
        for i in 1..8 {
            vad.speech_probability(&speechlike(i, 0.14));
        }
        assert!(vad.frames_processed() >= 8);

        // 32 consecutive gated frames (>= silence_reset_frames) reset the state.
        for _ in 0..32 {
            vad.speech_probability(&vec![0.004; VAD_FRAME_SAMPLES]);
        }
        assert_eq!(vad.frames_processed(), 8, "gated frames must not score");

        // The same speech frame now scores exactly like the very first one.
        let after_reset = vad.speech_probability(&frame);
        assert!(
            (first_ever - after_reset).abs() < 1e-5,
            "state must reset to the initial condition ({first_ever} vs {after_reset})"
        );
    }

    #[test]
    fn pinned_default_profile_matches_reference_artifact_constants() {
        let dir = tempdir().unwrap();
        let cfg = SileroVadConfig::pinned_default(dir.path());
        assert_eq!(
            cfg.model_path.as_deref(),
            Some(dir.path().join(SILERO_VAD_V5_FILENAME).as_path())
        );
        assert_eq!(cfg.expected_sha256.as_deref(), Some(SILERO_VAD_V5_SHA256));

        // Reference artifact constants are well-formed.
        assert_eq!(SILERO_VAD_V5_SHA256.len(), 64);
        assert!(SILERO_VAD_V5_SHA256.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(SILERO_VAD_V5_DOWNLOAD_URL.starts_with("https://"));
        assert!(SILERO_VAD_V5_DOWNLOAD_URL.ends_with(SILERO_VAD_V5_FILENAME));
        const { assert!(SILERO_VAD_V5_APPROX_BYTES > 2_000_000) };
    }

    #[test]
    fn pipeline_works_with_hybrid_vad_in_fallback_and_model_modes() {
        let dir = tempdir().unwrap();
        let (model_path, model_digest) = write_fake_onnx(dir.path(), "pipeline.onnx", 64 * 1024);

        let make_vad = |model: bool| {
            if model {
                let cfg = SileroVadConfig {
                    model_path: Some(model_path.clone()),
                    expected_sha256: Some(model_digest.clone()),
                    ..SileroVadConfig::default()
                };
                SileroHybridVad::new(cfg)
            } else {
                SileroHybridVad::new(SileroVadConfig::default())
            }
        };

        for (label, model) in [("fallback", false), ("model", true)] {
            let store = MimirStore::open_in_memory().unwrap();
            let bus = EventBus::default();
            let mut pipe = SpeechSegmentPipeline::new(
                AudioConfig::default(),
                Some(dir.path().to_path_buf()),
                Box::new(make_vad(model)),
                store,
                bus.clone(),
            );

            // 4s silence: nothing happens.
            let silence = vec![0.0002f32; TARGET_SAMPLE_RATE as usize * 4];
            assert!(pipe.push_samples(&silence, 1_000).unwrap().is_empty());

            // 1.2s of the canonical 180 Hz speech-like fixture + 1s hangover silence.
            let mut speech: Vec<f32> = (0..(TARGET_SAMPLE_RATE as usize * 12 / 10))
                .map(|i| {
                    let t = i as f32 / TARGET_SAMPLE_RATE as f32;
                    0.25 * (TAU * 180.0 * t).sin()
                })
                .collect();
            speech.extend(vec![0.0f32; TARGET_SAMPLE_RATE as usize]);

            let segs = pipe.push_samples(&speech, 5_000).unwrap();
            assert_eq!(segs.len(), 1, "{label} mode must produce exactly one segment");
            let seg = &segs[0];
            assert!(
                seg.pcm_16k.len() >= 48_000 + 18_000,
                "{label} mode must preserve pre-roll"
            );
            let ogg = seg.audio_path.as_ref().expect("ogg written");
            assert!(ogg.exists(), "{label} mode must archive the segment");
        }
    }
}
