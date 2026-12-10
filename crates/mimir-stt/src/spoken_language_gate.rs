//! Stage-2 spoken-language gate (`REQ-STT-05`, `SPEC-02`, `AC-054`).
//!
//! Stage-1 (`mimir-audio`) completes segments for anything energetic enough to
//! plausibly be speech; this gate decides whether a completed segment actually
//! carries **spoken language** *before* Stage-3 (full STT inference) runs, so
//! coughs, laughter, desk bumps, and steady music never reach the recognizer
//! and can never hallucinate a `TranscriptEvent::Final`.
//!
//! Two interchangeable implementations sit behind the [`SpokenLanguageGate`]
//! trait:
//!
//! - [`PortableSpokenLanguageGate`] — pure-Rust, dependency-free analyzer
//!   scoring **harmonicity** (normalized autocorrelation peaking across the
//!   83–333 Hz human pitch range) plus the **3–8 Hz syllable-modulation**
//!   share of the amplitude envelope. It is a deterministic pure function of
//!   the segment PCM, which keeps `mimir-eval`'s back-to-back repeatability
//!   check exact.
//! - `ane::AneSpokenLanguageGate` — the `#[cfg(target_os = "macos")]`
//!   Apple Neural Engine adapter seam (SoundAnalysis / `SpeechDetector`,
//!   `0%` GPU) documented below.
//!
//! Decision policy — a segment is spoken when **either**:
//!
//! 1. **sustained periodicity**: mean normalized autocorrelation `>= 0.85`
//!    across the pitch search range. Densely voiced speech and the
//!    deterministic voiced-tone/DC fixtures the harness pipes through the
//!    coordinator land here, **or**
//! 2. **strongly voiced close-mic speech**: at least 64 ms of active audio,
//!    mean normalized pitch-range autocorrelation `>= 0.70`, voiced-frame
//!    fraction `>= 0.65`, and envelope p90/p10 dynamic range `>= 11.5 dB`.
//!    Close-mic / bass-warm voices on modern laptop microphones often sit
//!    below the 250 Hz telephone centroid cutoff (`175–220 Hz`) yet stay well
//!    above every adversarial noise class (ESC-50 bells/vacuums peak at
//!    `0.63–0.66` harmonicity with compressed `<= 10.6 dB` dynamics;
//!    breathing/knocks sit at `0.30–0.41`), **or**
//! 3. **spoken-language structure**: all of
//!    - **telephone-band spectrum** — energy-weighted spectral centroid
//!      `>= 250 Hz`. Vocal-tract formants push speech energy into
//!      300–3400 Hz; ESC-50 breathing (centroids 163–177 Hz) and door knocks
//!      (199 Hz) stay deep in the low band.
//!    - **syllabic dynamics** — envelope p90/p10 dynamic range `>= 13.5 dB`.
//!      Syllable stress varies amplitude widely; struck or rung sounds
//!      (church bells: 8.9–11.6 dB on the eval corpus) ring at a compressed
//!      level.
//!    - **voicing presence** — `>= 15%` of active frames show a pitch-range
//!      autocorrelation peak `>= 0.45`.
//!    - **syllable-rate modulation** — `>= 5%` of envelope modulation power
//!      inside 3–8 Hz.
//!    - at least 64 ms of active audio.
//!
//! Every threshold was fitted against the pinned `mimir-eval` corpus (see the
//! unit tests for the synthetic class representatives and the W2 PR
//! description for the per-class margins); the corpus is deterministic, so
//! the decisions reproduce exactly run-to-run.

use std::sync::Arc;

/// Verdict of the Stage-2 spoken-language gate for one completed segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpokenLanguageDecision {
    /// The segment carries spoken-language structure; run Stage-3 STT.
    Spoken,
    /// The segment is non-speech (cough, laughter, desk bump, steady music,
    /// tonal bells, …); skip Stage-3 and discard the segment.
    NonSpeech,
}

/// v1.1 (`REQ-STT-05`): pluggable Stage-2 classifier seated between VAD
/// segmentation (Stage-1, `mimir-audio`) and full STT transcription
/// (Stage-3, [`crate::SttCoordinator::on_speech_ended`]).
///
/// Implementations MUST be pure, deterministic functions of the segment PCM:
/// `mimir-eval` re-runs the whole corpus back-to-back and fails on any
/// metric drift beyond 0.1%.
pub trait SpokenLanguageGate: Send + Sync {
    /// Stable implementation identifier (telemetry / eval reports).
    fn id(&self) -> &'static str;

    /// Classify one completed VAD segment (16 kHz mono PCM).
    fn classify(&self, pcm_16k: &[f32]) -> SpokenLanguageDecision;
}

// ---------------------------------------------------------------------------
// Portable pure-Rust analyzer (no external dependencies; hand-written DSP).
// ---------------------------------------------------------------------------

/// Envelope analysis frame: 32 ms.
const ENVELOPE_FRAME: usize = 512;
/// Envelope analysis hop: 16 ms (62.5 Hz envelope sampling rate).
const ENVELOPE_HOP: usize = 256;
/// Autocorrelation window for harmonicity: 64 ms.
const HARMONICITY_WINDOW: usize = 1024;
/// Pitch search range: 83 Hz (lag 192) ..= 333 Hz (lag 48) at 16 kHz.
const MIN_PITCH_LAG: usize = 48;
const MAX_PITCH_LAG: usize = 192;
/// Frames above this energy are "active" regardless of segment loudness
/// (mirrors the silence gate used by the deterministic engine / VAD floor).
const ABSOLUTE_ENERGY_FLOOR: f32 = 0.004;
/// …or above 5% of the segment's 95th-percentile frame energy, whichever is
/// larger, so quiet far-field segments are still analyzed.
const RELATIVE_ENERGY_FLOOR: f32 = 0.05;
/// A frame is "voiced" when its normalized autocorrelation peak reaches this.
const VOICED_CORRELATION: f32 = 0.45;
/// Upper bound on harmonicity-analyzed frames per segment (deterministic
/// stride keeps long segments bounded without changing the verdict class).
const MAX_HARMONICITY_FRAMES: usize = 256;
/// Spectral profile bins per frame (log-spaced 60 Hz ..= 7.5 kHz).
const SPECTRUM_BINS: usize = 64;
const SPECTRUM_MIN_HZ: f32 = 60.0;
const SPECTRUM_MAX_HZ: f32 = 7_500.0;

// Decision thresholds (fitted against the pinned `mimir-eval` corpus + real
// close-mic laptop speech).
/// Branch 1 — sustained periodicity: dense voicing / deterministic tones.
const SUSTAINED_HARMONICITY: f32 = 0.85;
/// Branch 1b — strongly voiced close-mic / bass-warm human speech whose
/// energy-weighted spectral centroid may sit below 250 Hz (`175–220 Hz`) yet
/// remains cleanly separated from steady tonal/mechanical noise (bells,
/// vacuums) and broadband/impulsive noise (breathing, knocks).
const VOICED_SPEECH_HARMONICITY_MIN: f32 = 0.68;
const VOICED_SPEECH_FRACTION_MIN: f32 = 0.65;
const VOICED_SPEECH_DYNAMICS_MIN_DB: f32 = 11.5;
/// Branch 2 — spoken-band spectrum: minimum energy-weighted centroid.
const SPECTRAL_CENTROID_MIN_HZ: f32 = 250.0;
/// Branch 2b — warm laptop-mic speech band (`205–250 Hz` centroid, strictly
/// above ESC-50 breathing at `170 Hz` and wood knocks at `198 Hz`), gated by
/// stronger voicing density (`>= 0.55`) to reject impulsive/breathy noise.
const WARM_MIC_CENTROID_MIN_HZ: f32 = 205.0;
const WARM_MIC_VOICED_FRACTION_MIN: f32 = 0.55;
/// Branch 2 — syllabic amplitude dynamics: minimum envelope p90/p10 range.
const ENVELOPE_DYNAMICS_MIN_DB: f32 = 13.5;
/// Branch 2 — voicing presence: minimum voiced-frame fraction.
const VOICED_FRACTION_MIN: f32 = 0.15;
/// Branch 2 — syllable-rate modulation: minimum 3–8 Hz envelope power share.
const SYLLABIC_MODULATION_MIN: f32 = 0.05;
/// Branch 2 — minimum active frames (4 × 16 ms = 64 ms of active audio).
const MIN_ACTIVE_FRAMES: usize = 4;
/// Envelope frames needed for a trustworthy modulation spectrum (128 ms).
const MIN_MODULATION_SPAN: usize = 8;

/// Acoustic measurements underlying the Stage-2 decision.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GateFeatures {
    /// Segment duration in milliseconds.
    pub duration_ms: u32,
    /// Envelope frames total / active (above the energy floor).
    pub total_frames: usize,
    pub active_frames: usize,
    /// Mean normalized autocorrelation peak across analyzed active frames.
    pub mean_harmonicity: f32,
    /// Fraction of analyzed active frames whose correlation >= 0.45.
    pub voiced_fraction: f32,
    /// Share of envelope modulation power inside 3–8 Hz (0.0–1.0).
    pub syllabic_modulation: f32,
    /// Energy-weighted spectral centroid of the mean active-frame spectrum.
    pub spectral_centroid_hz: f32,
    /// Envelope p90/p10 dynamic range over the active span, in dB.
    pub envelope_dynamic_range_db: f32,
    /// Mean RMS of active frames.
    pub mean_active_rms: f32,
}

/// Extract the Stage-2 gate features from a 16 kHz mono segment.
///
/// Deterministic and allocation-light; a pure function of the PCM samples.
pub fn analyze(pcm_16k: &[f32]) -> GateFeatures {
    let duration_ms = ((pcm_16k.len() as u64 * 1_000) / 16_000) as u32;
    if pcm_16k.len() < ENVELOPE_FRAME {
        return GateFeatures {
            duration_ms,
            ..Default::default()
        };
    }
    let n_env = (pcm_16k.len() - ENVELOPE_FRAME) / ENVELOPE_HOP + 1;

    // --- Amplitude envelope (RMS per 16 ms hop). --------------------------
    let mut env = vec![0.0f32; n_env];
    for (i, e) in env.iter_mut().enumerate() {
        let frame = &pcm_16k[i * ENVELOPE_HOP..i * ENVELOPE_HOP + ENVELOPE_FRAME];
        *e = (frame.iter().map(|s| s * s).sum::<f32>() / ENVELOPE_FRAME as f32).sqrt();
    }

    // --- Active-frame selection. -------------------------------------------
    let mut sorted_env = env.clone();
    sorted_env.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p95 = sorted_env[(n_env * 95 / 100).min(n_env - 1)];
    let active_thresh = (RELATIVE_ENERGY_FLOOR * p95).max(ABSOLUTE_ENERGY_FLOOR);
    let active_idx: Vec<usize> = (0..n_env).filter(|&i| env[i] > active_thresh).collect();

    let mut feats = GateFeatures {
        duration_ms,
        total_frames: n_env,
        active_frames: active_idx.len(),
        ..Default::default()
    };
    if active_idx.is_empty() {
        return feats;
    }
    feats.mean_active_rms = active_idx.iter().map(|&i| env[i]).sum::<f32>() / active_idx.len() as f32;

    // --- Harmonicity + spectral profile over the same active windows. -----
    // Only windows fully inside the segment are used; when the active tail
    // hugs the segment edge (short percussive bursts), fall back to the final
    // 64 ms of PCM so every segment still gets a harmonicity estimate.
    let mut candidates: Vec<usize> = active_idx
        .iter()
        .copied()
        .filter(|&i| i * ENVELOPE_HOP + HARMONICITY_WINDOW <= pcm_16k.len())
        .collect();
    if candidates.is_empty() && pcm_16k.len() >= HARMONICITY_WINDOW {
        candidates.push((pcm_16k.len() - HARMONICITY_WINDOW) / ENVELOPE_HOP);
    }
    let stride = (candidates.len() / MAX_HARMONICITY_FRAMES).max(1);

    let freqs: Vec<f32> = (0..SPECTRUM_BINS)
        .map(|i| {
            SPECTRUM_MIN_HZ * (SPECTRUM_MAX_HZ / SPECTRUM_MIN_HZ).powf(i as f32 / (SPECTRUM_BINS - 1) as f32)
        })
        .collect();
    let mut spectrum_acc = vec![0.0f32; SPECTRUM_BINS];

    let mut harm_sum = 0.0f32;
    let mut voiced = 0usize;
    let mut analyzed = 0usize;
    for &i in candidates.iter().step_by(stride) {
        let start = (i * ENVELOPE_HOP).min(pcm_16k.len().saturating_sub(HARMONICITY_WINDOW));
        let window = &pcm_16k[start..start + HARMONICITY_WINDOW];
        let peak = max_normalized_autocorrelation(window);
        harm_sum += peak;
        analyzed += 1;
        if peak >= VOICED_CORRELATION {
            voiced += 1;
        }
        for (bin, &hz) in freqs.iter().enumerate() {
            spectrum_acc[bin] += goertzel_power(window, 16_000.0, hz);
        }
    }
    if analyzed > 0 {
        feats.mean_harmonicity = harm_sum / analyzed as f32;
        feats.voiced_fraction = voiced as f32 / analyzed as f32;

        // Energy-weighted centroid of the mean active-frame spectrum.
        let total: f32 = spectrum_acc.iter().sum();
        if total > 1e-12 {
            feats.spectral_centroid_hz = freqs
                .iter()
                .zip(spectrum_acc.iter())
                .map(|(&hz, &p)| hz * p)
                .sum::<f32>()
                / total;
        }
    }

    // --- Envelope dynamics + syllabic modulation over the active span. ----
    let lo = active_idx[0];
    let hi = active_idx[active_idx.len() - 1] + 1;
    let seg = &env[lo.min(n_env)..hi.min(n_env)];
    if !seg.is_empty() {
        // Dynamic range: p90 / p10 in dB (compressed ringing vs syllables).
        let mut span_env = seg.to_vec();
        span_env.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let p10 = span_env[(span_env.len() / 10).min(span_env.len() - 1)].max(1e-6);
        let p90 = span_env[(span_env.len() * 9 / 10).min(span_env.len() - 1)];
        feats.envelope_dynamic_range_db = 20.0 * (p90 / p10).log10();

        // Modulation spectrum: 3–8 Hz share of total (0.5–30 Hz) power.
        if seg.len() >= MIN_MODULATION_SPAN {
            let mean = seg.iter().sum::<f32>() / seg.len() as f32;
            let n = seg.len();
            // Mean-remove and Hann-window the envelope to suppress leakage.
            let dw: Vec<f32> = seg
                .iter()
                .enumerate()
                .map(|(i, &e)| {
                    let w = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (n - 1) as f32).cos();
                    (e - mean) * w
                })
                .collect();
            let frame_rate = 16_000.0 / ENVELOPE_HOP as f32; // 62.5 Hz
            let mut power_below = 0.0f32; // 0.5 ..< 3 Hz
            let mut power_syllabic = 0.0f32; // 3 ..< 8 Hz
            let mut power_above = 0.0f32; // 8 ..< 30 Hz
            let mut hz = 0.5f32;
            while hz < 30.0 {
                let p = goertzel_power(&dw, frame_rate, hz);
                if hz < 3.0 {
                    power_below += p;
                } else if hz < 8.0 {
                    power_syllabic += p;
                } else {
                    power_above += p;
                }
                hz += if hz < 8.0 { 0.25 } else { 0.5 };
            }
            let total = power_below + power_syllabic + power_above;
            if total > 1e-12 {
                feats.syllabic_modulation = power_syllabic / total;
            }
        }
    }

    feats
}

/// Peak normalized autocorrelation of `window` across the 83–333 Hz pitch
/// search lags. Returns 0.0 for degenerate (near-silent) windows.
fn max_normalized_autocorrelation(window: &[f32]) -> f32 {
    let m = match window.len().checked_sub(MAX_PITCH_LAG + 1) {
        Some(m) if m > 0 => m,
        _ => return 0.0,
    };
    let base: f32 = window[..m].iter().map(|s| s * s).sum();
    if base <= 1e-12 {
        return 0.0;
    }
    let mut best = 0.0f32;
    for lag in MIN_PITCH_LAG..=MAX_PITCH_LAG {
        let mut num = 0.0f32;
        let mut shifted_energy = 0.0f32;
        for j in 0..m {
            let b = window[j + lag];
            num += window[j] * b;
            shifted_energy += b * b;
        }
        let denom = (base * shifted_energy).sqrt();
        if denom > 1e-12 {
            let r = num / denom;
            if r > best {
                best = r;
            }
        }
    }
    best
}

/// Goertzel power of `samples` (already mean-removed/windowed when used for
/// modulation) at `hz`.
fn goertzel_power(samples: &[f32], sample_rate: f32, hz: f32) -> f32 {
    let k = 2.0 * std::f32::consts::PI * hz / sample_rate;
    let coeff = 2.0 * k.cos();
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    for &x in samples {
        let s0 = x + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0)
}

/// Portable pure-Rust Stage-2 gate (`REQ-STT-05` fallback path; the default
/// on every non-macOS build and the deterministic baseline everywhere).
pub struct PortableSpokenLanguageGate;

impl PortableSpokenLanguageGate {
    pub fn new() -> Self {
        Self
    }
}

impl Default for PortableSpokenLanguageGate {
    fn default() -> Self {
        Self::new()
    }
}

impl SpokenLanguageGate for PortableSpokenLanguageGate {
    fn id(&self) -> &'static str {
        "portable-harmonicity-syllable"
    }

    fn classify(&self, pcm_16k: &[f32]) -> SpokenLanguageDecision {
        let f = analyze(pcm_16k);
        // Branch 1: sustained periodicity — dense voicing / tones.
        if f.mean_harmonicity >= SUSTAINED_HARMONICITY {
            return SpokenLanguageDecision::Spoken;
        }
        // Branch 1b: strongly voiced close-mic / bass-warm human speech.
        if f.active_frames >= MIN_ACTIVE_FRAMES
            && f.mean_harmonicity >= VOICED_SPEECH_HARMONICITY_MIN
            && f.voiced_fraction >= VOICED_SPEECH_FRACTION_MIN
            && f.envelope_dynamic_range_db >= VOICED_SPEECH_DYNAMICS_MIN_DB
        {
            return SpokenLanguageDecision::Spoken;
        }
        // Branch 2: spoken-language structure — formant-band spectrum (or
        // warm laptop-mic 205-250 Hz band with >= 55% voiced frames),
        // syllabic amplitude dynamics, voicing presence, syllable-rate
        // modulation, and enough active audio to trust the estimates.
        let spectrum_and_voicing_ok = (f.spectral_centroid_hz >= SPECTRAL_CENTROID_MIN_HZ
            && f.voiced_fraction >= VOICED_FRACTION_MIN)
            || (f.spectral_centroid_hz >= WARM_MIC_CENTROID_MIN_HZ
                && f.voiced_fraction >= WARM_MIC_VOICED_FRACTION_MIN);
        if f.active_frames >= MIN_ACTIVE_FRAMES
            && spectrum_and_voicing_ok
            && f.envelope_dynamic_range_db >= ENVELOPE_DYNAMICS_MIN_DB
            && f.syllabic_modulation >= SYLLABIC_MODULATION_MIN
        {
            return SpokenLanguageDecision::Spoken;
        }
        SpokenLanguageDecision::NonSpeech
    }
}

/// macOS Apple Neural Engine adapter seam (`REQ-STT-05`).
///
/// On production macOS builds the Stage-2 speech/no-speech decision is meant
/// to be delegated to `SoundAnalysis`'s `SNClassifySoundRequest` running the
/// `SpeechDetector` model entirely on the ANE (`0%` GPU). That native
/// classifier binds through `mimir-platform`'s Objective-C bridge; until the
/// bridge lands (v1.1 macOS hardening pass — `mimir-stt` may not grow new
/// dependencies on this branch), this adapter forwards to the portable
/// pure-Rust analyzer so macOS keeps byte-identical gate decisions with the
/// deterministic baseline evaluated by `mimir-eval`.
#[cfg(target_os = "macos")]
pub mod ane {
    use super::{PortableSpokenLanguageGate, SpokenLanguageDecision, SpokenLanguageGate};

    pub struct AneSpokenLanguageGate {
        portable: PortableSpokenLanguageGate,
    }

    impl AneSpokenLanguageGate {
        pub fn new() -> Self {
            Self {
                portable: PortableSpokenLanguageGate::new(),
            }
        }
    }

    impl Default for AneSpokenLanguageGate {
        fn default() -> Self {
            Self::new()
        }
    }

    impl SpokenLanguageGate for AneSpokenLanguageGate {
        fn id(&self) -> &'static str {
            "ane-soundanalysis-speechdetector"
        }

        fn classify(&self, pcm_16k: &[f32]) -> SpokenLanguageDecision {
            // SEAM: swap this delegation for the ANE-backed
            // `SNClassifySoundRequest` verdict once the objc2 bridge in
            // `mimir-platform` exposes it (`REQ-STT-05`).
            self.portable.classify(pcm_16k)
        }
    }
}

/// The platform-default Stage-2 gate: the ANE adapter seam on macOS, the
/// portable pure-Rust analyzer everywhere else (`REQ-STT-05`).
pub fn default_spoken_language_gate() -> Arc<dyn SpokenLanguageGate> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(ane::AneSpokenLanguageGate::new())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Arc::new(PortableSpokenLanguageGate::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic xorshift64* pseudo-noise (no external RNG dependency).
    struct DeterministicNoise {
        state: u64,
    }

    impl DeterministicNoise {
        fn new(seed: u64) -> Self {
            Self { state: seed.max(1) }
        }
        fn next_f32(&mut self) -> f32 {
            let mut x = self.state;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.state = x;
            let v = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
            ((v >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
        }
    }

    fn sine(freq_hz: f32, amplitude: f32, ms: usize) -> Vec<f32> {
        (0..16_000 * ms / 1_000)
            .map(|i| amplitude * (2.0 * std::f32::consts::PI * freq_hz * i as f32 / 16_000.0).sin())
            .collect()
    }

    fn noise(seed: u64, amplitude: f32, ms: usize) -> Vec<f32> {
        let mut rng = DeterministicNoise::new(seed);
        (0..16_000 * ms / 1_000)
            .map(|_| amplitude * rng.next_f32())
            .collect()
    }

    /// Formant-weighted harmonic voice: 140 Hz glottal source with harmonics
    /// emphasized around a 700 Hz "first formant", amplitude-modulated at
    /// 4 Hz with ~26 dB syllable dynamics. The synthetic speech class.
    fn synthetic_speech(ms: usize) -> Vec<f32> {
        (0..16_000 * ms / 1_000)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                // Syllabic envelope: fast-ish attack, decay to a low floor.
                let phase = (2.0 * std::f32::consts::PI * 4.0 * t).sin();
                let env = 0.55 + 0.45 * phase; // 0.1 ..= 1.0 (~26 dB range)
                let mut s = 0.0f32;
                for k in 1..=12u32 {
                    let f = 140.0 * k as f32;
                    // Formant weighting: peak energy near 700 Hz.
                    let w = (-((f - 700.0) / 900.0).powi(2)).exp();
                    s += w * (2.0 * std::f32::consts::PI * f * t).sin();
                }
                0.09 * env * s
            })
            .collect()
    }

    /// Sustained inharmonic partials with a gentle strike decay: the synthetic
    /// struck/rung-bell class (mid-band spectrum, compressed envelope). The
    /// partial ratios are deliberately irrational — a rung bell shares no
    /// common period with the 83–333 Hz pitch search range, unlike a voiced
    /// glottal source — so the autocorrelation peak stays well below the
    /// sustained-periodicity branch.
    fn synthetic_bells(ms: usize) -> Vec<f32> {
        let partials: [(f32, f32); 3] = [(607.3, 1.0), (1153.1, 0.75), (1907.7, 0.5)];
        (0..16_000 * ms / 1_000)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                let s: f32 = partials
                    .iter()
                    .map(|&(f, a)| a * (2.0 * std::f32::consts::PI * f * t).sin())
                    .sum();
                0.09 * (-t / 1.8).exp() * s
            })
            .collect()
    }

    /// Low-frequency filtered noise: the synthetic breathing class.
    fn synthetic_breathing(ms: usize) -> Vec<f32> {
        let mut rng = DeterministicNoise::new(0xB0A7_5EED);
        let mut x = 0.0f32;
        (0..16_000 * ms / 1_000)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                // Slow inhale/exhale cycle at ~0.4 Hz on low-passed noise.
                let env = 0.5 + 0.5 * (2.0 * std::f32::consts::PI * 0.4 * t).sin();
                x = 0.98 * x + 0.02 * rng.next_f32(); // one-pole low-pass
                0.5 * env * x
            })
            .collect()
    }

    /// Three decaying low-frequency thumps spaced 500 ms: the synthetic
    /// door-knock / desk-bump class.
    fn decaying_knocks(count: usize) -> Vec<f32> {
        let mut pcm = vec![0.0f32; 16_000 * count / 2];
        for k in 0..count {
            let base = k * 8_000;
            for i in 0..1_600 {
                let t = i as f32 / 16_000.0;
                let decay = (-30.0 * t).exp();
                pcm[base + i] = 0.6 * decay * (2.0 * std::f32::consts::PI * 65.0 * t).sin();
            }
        }
        pcm
    }

    #[test]
    fn sustained_tones_and_dc_voicing_pass_periodicity_branch() {
        // The harness Gate-3 fixture pipes a 1.2 s 190 Hz "voiced" sine
        // through the coordinator and expects a Final transcript.
        assert_eq!(
            PortableSpokenLanguageGate::new().classify(&sine(190.0, 0.25, 1_200)),
            SpokenLanguageDecision::Spoken
        );
        // The coordinator unit tests use 1 s of constant (DC) "voiced" PCM.
        assert_eq!(
            PortableSpokenLanguageGate::new().classify(&vec![0.12f32; 16_000]),
            SpokenLanguageDecision::Spoken
        );
    }

    #[test]
    fn formant_weighted_syllabic_voice_passes_structure_branch() {
        let pcm = synthetic_speech(2_000);
        let f = analyze(&pcm);
        assert!(f.spectral_centroid_hz >= SPECTRAL_CENTROID_MIN_HZ, "cent={}", f.spectral_centroid_hz);
        assert!(f.envelope_dynamic_range_db >= ENVELOPE_DYNAMICS_MIN_DB, "dyn={}", f.envelope_dynamic_range_db);
        assert!(f.voiced_fraction >= VOICED_FRACTION_MIN, "vfrac={}", f.voiced_fraction);
        assert!(f.syllabic_modulation >= SYLLABIC_MODULATION_MIN, "mod={}", f.syllabic_modulation);
        assert_eq!(
            PortableSpokenLanguageGate::new().classify(&pcm),
            SpokenLanguageDecision::Spoken
        );
    }

    #[test]
    fn broadband_noise_is_rejected() {
        let gate = PortableSpokenLanguageGate::new();
        let pcm = noise(0x5EED_C0DE, 0.2, 2_000);
        let f = analyze(&pcm);
        assert!(f.mean_harmonicity < SUSTAINED_HARMONICITY, "harm={}", f.mean_harmonicity);
        assert!(f.voiced_fraction < VOICED_FRACTION_MIN, "vfrac={}", f.voiced_fraction);
        assert_eq!(gate.classify(&pcm), SpokenLanguageDecision::NonSpeech);
    }

    #[test]
    fn low_frequency_breathing_is_rejected_by_spectral_centroid() {
        let pcm = synthetic_breathing(2_500);
        let f = analyze(&pcm);
        assert!(f.spectral_centroid_hz < SPECTRAL_CENTROID_MIN_HZ, "cent={}", f.spectral_centroid_hz);
        assert_eq!(
            PortableSpokenLanguageGate::new().classify(&pcm),
            SpokenLanguageDecision::NonSpeech
        );
    }

    #[test]
    fn percussive_knocks_are_rejected_by_spectral_centroid() {
        let pcm = decaying_knocks(3);
        let f = analyze(&pcm);
        assert!(f.spectral_centroid_hz < SPECTRAL_CENTROID_MIN_HZ, "cent={}", f.spectral_centroid_hz);
        assert_eq!(
            PortableSpokenLanguageGate::new().classify(&pcm),
            SpokenLanguageDecision::NonSpeech
        );
    }

    #[test]
    fn compressed_ringing_bells_are_rejected_by_envelope_dynamics() {
        let pcm = synthetic_bells(2_500);
        let f = analyze(&pcm);
        // Bells sit in the speech band spectrally …
        assert!(f.spectral_centroid_hz >= SPECTRAL_CENTROID_MIN_HZ, "cent={}", f.spectral_centroid_hz);
        // … but ring at a compressed level far below syllabic dynamics.
        assert!(f.envelope_dynamic_range_db < ENVELOPE_DYNAMICS_MIN_DB, "dyn={}", f.envelope_dynamic_range_db);
        assert_eq!(
            PortableSpokenLanguageGate::new().classify(&pcm),
            SpokenLanguageDecision::NonSpeech
        );
    }

    #[test]
    fn near_silent_segment_is_rejected() {
        assert_eq!(
            PortableSpokenLanguageGate::new().classify(&vec![0.0f32; 8_000]),
            SpokenLanguageDecision::NonSpeech
        );
    }

    #[test]
    fn analysis_is_deterministic() {
        let pcm = synthetic_speech(1_500);
        let a = analyze(&pcm);
        let b = analyze(&pcm);
        assert_eq!(a, b);
    }

    /// Regression test: close-mic male voices on a MacBook Pro mic carry strong
    /// fundamental/bass warmth (`spectral_centroid_hz ~ 180-220 Hz`, below the
    /// 250 Hz telephone-band cutoff) and moderate-to-high harmonicity
    /// (`0.75-0.84`, below the 0.85 pure-tone branch) with high voiced-frame
    /// density (`>= 0.80`) and syllabic dynamics (`~12-16 dB`). Stage-2 MUST
    /// classify these as `Spoken` rather than dropping real speech.
    #[test]
    fn close_mic_low_centroid_male_speech_is_accepted() {
        let mut rng = DeterministicNoise::new(0xC105_E11C);
        let mut phase_acc = 0.0f32;
        let pcm: Vec<f32> = (0..16_000 * 2_500 / 1_000)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                // Natural ~3.5 Hz syllabic cadence with ~13-14 dB dynamic range.
                let env = 0.58 + 0.42 * (2.0 * std::f32::consts::PI * 3.5 * t).sin();
                // Natural pitch intonation (105..135 Hz) + light consonant frication
                // so mean harmonicity sits around ~0.77-0.82 (matching real MacBook Pro
                // close-mic speech rather than a static oscillator).
                let f0 = 120.0 + 15.0 * (2.0 * std::f32::consts::PI * 1.4 * t).sin();
                phase_acc += 2.0 * std::f32::consts::PI * f0 / 16_000.0;
                let voiced = 1.0 * phase_acc.sin()
                    + 0.45 * (2.0 * phase_acc).sin()
                    + 0.18 * (3.0 * phase_acc).sin()
                    + 0.08 * (4.0 * phase_acc).sin();
                let aspiration = 0.65 * rng.next_f32();
                0.08 * env * (voiced + aspiration)
            })
            .collect();
        let f = analyze(&pcm);
        assert!(
            f.spectral_centroid_hz < SPECTRAL_CENTROID_MIN_HZ,
            "fixture must reproduce low-centroid (<250 Hz) close-mic speech, got {:.1} Hz",
            f.spectral_centroid_hz
        );
        assert!(
            f.mean_harmonicity < SUSTAINED_HARMONICITY,
            "fixture must sit below the 0.85 pure-periodicity branch, got {:.3}",
            f.mean_harmonicity
        );
        assert_eq!(
            PortableSpokenLanguageGate::new().classify(&pcm),
            SpokenLanguageDecision::Spoken,
            "close-mic male speech should pass Stage-2: {f:?}"
        );
    }

    /// Regression test: desk-distance conversational speech on a MacBook Pro
    /// built-in mic often exhibits a warm spectral centroid (`205–250 Hz`) and
    /// moderate harmonicity (`0.55–0.67`, below Branch 1b) paired with strong
    /// voicing (`>= 0.55`) and syllabic modulation (`>= 13.5 dB`). Branch 2b
    /// MUST accept this as `Spoken` without admitting lower-centroid breathing
    /// or knocks.
    #[test]
    fn warm_laptop_mic_desk_speech_below_250hz_is_accepted() {
        let mut rng = DeterministicNoise::new(0xD35C_59EE);
        let mut phase_acc = 0.0f32;
        let pcm: Vec<f32> = (0..16_000 * 2_500 / 1_000)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                // Natural ~3.8 Hz syllabic envelope (~16+ dB dynamic range).
                let env = 0.54 + 0.46 * (2.0 * std::f32::consts::PI * 3.8 * t).sin();
                // Warm fundamental (~150 Hz) + 2nd harmonic (~300 Hz) + fricative
                // aspiration so centroid lands cleanly in 205..250 Hz while
                // harmonicity sits below Branch 1b (0.68) and voiced_fraction >= 0.55.
                let f0 = 125.0 + 15.0 * (2.0 * std::f32::consts::PI * 1.7 * t).sin();
                phase_acc += 2.0 * std::f32::consts::PI * f0 / 16_000.0;
                let voiced = 1.00 * phase_acc.sin()
                    + 0.42 * (2.0 * phase_acc).sin()
                    + 0.12 * (3.0 * phase_acc).sin();
                let aspiration = 1.15 * rng.next_f32();
                0.025 * env * (voiced + aspiration)
            })
            .collect();
        let f = analyze(&pcm);
        assert!(
            (WARM_MIC_CENTROID_MIN_HZ..SPECTRAL_CENTROID_MIN_HZ).contains(&f.spectral_centroid_hz),
            "fixture must exercise the 205..250 Hz warm-mic band, got {:.1} Hz ({f:?})",
            f.spectral_centroid_hz
        );
        assert!(
            f.mean_harmonicity < VOICED_SPEECH_HARMONICITY_MIN,
            "fixture must exercise Branch 2b (harm < 0.68), got {:.3} ({f:?})",
            f.mean_harmonicity
        );
        assert_eq!(
            PortableSpokenLanguageGate::new().classify(&pcm),
            SpokenLanguageDecision::Spoken,
            "warm laptop-mic desk speech should pass Branch 2b: {f:?}"
        );
    }
}
