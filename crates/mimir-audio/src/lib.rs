//! `mimir-audio`: Energy-efficient microphone capture (`cpal`), pinned-device
//! fallback, lock-free SPSC ring buffer (`ringbuf`), resampling (`rubato`),
//! two-stage VAD with 3s pre-roll (`SileroHybridVad` with optional verified
//! Silero VAD v5 INT8 ONNX model + `EnergySpectralVad` fallback), VAD-gated
//! Opus/Ogg disk archiving, and immediate secret-triggered `.ogg` scrubbing
//! (`SPEC-01`, `SPEC-11`).
//!
//! v1.1 adds the 4-stage low-power earshot cascade (`REQ-AUD-06`,
//! `REQ-AUD-07`): a Stage-0 pre-resampler noise-floor gate with a 3 s raw
//! pre-roll ring inside [`StreamingResampler`], and a Stage-1 `earshot`
//! micro-VAD gate with [`AudioWakeNotify`] edge wakeups inside
//! [`SpeechSegmentPipeline`] (see [`cascade`]).

use anyhow::{Context, Result};
use chrono::{TimeZone, Utc};
use mimir_core::config::{AudioConfig, RuntimeAudioTuning};
use mimir_core::{
    AudioEvent, EventBus, MimirEvent, MimirStore, RecordingMode, UtteranceId,
};
use ogg::writing::{PacketWriteEndInfo, PacketWriter};
use opus::{Application, Bitrate, Channels, Encoder};
use ringbuf::{
    traits::{Producer, Split},
    HeapRb,
};
use rubato::{FftFixedIn, Resampler};
use std::collections::VecDeque;
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod cascade;
pub mod silero;
pub use cascade::{
    AudioCascadeTelemetry, AudioWakeNotify, Stage0CascadeCounters, Stage1CascadeCounters,
    STAGE0_NOISE_FLOOR_DBFS, STAGE0_NOISE_FLOOR_MEAN_SQ, STAGE0_PRE_ROLL_SECS,
    STAGE0_RING_COMPACT_THRESHOLD, STAGE1_BACKLOG_CAP_FRAMES, STAGE1_BACKLOG_SECS,
    STAGE1_EARSHOT_FRAME_SAMPLES, STAGE1_ENERGY_WAKE_FRAMES, STAGE1_ENERGY_WAKE_RMS,
    STAGE1_SLEEP_AFTER_MS, STAGE1_WAKE_SUSTAINED_HALVES, STAGE1_WAKE_SUSTAINED_MS,
};
pub use silero::{
    SileroHybridVad, SileroModelStatus, SileroVadConfig, SILERO_VAD_V5_APPROX_BYTES,
    SILERO_VAD_V5_DOWNLOAD_URL, SILERO_VAD_V5_FILENAME, SILERO_VAD_V5_SHA256,
};

pub const TARGET_SAMPLE_RATE: u32 = 16_000;
/// 32 ms frame @ 16 kHz = 512 samples (matches Silero VAD v5 exact chunk size).
pub const VAD_FRAME_SAMPLES: usize = 512;
pub const VAD_FRAME_MS: i64 = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDeviceDescriptor {
    pub uid: String,
    pub display_name: String,
    pub is_default: bool,
}

/// Deterministic device selection & hot-plug fallback policy (`REQ-AUD-01`, `AC-001`).
pub struct DeviceSelector {
    pub pinned_uid: Option<String>,
    pub fallback_uids: Vec<String>,
    active_uid: Option<String>,
}

impl DeviceSelector {
    pub fn new(pinned_uid: Option<String>, fallback_uids: Vec<String>) -> Self {
        Self {
            pinned_uid,
            fallback_uids,
            active_uid: None,
        }
    }

    pub fn reconcile(&mut self, available: &[AudioDeviceDescriptor]) -> Option<(AudioDeviceDescriptor, Option<AudioEvent>)> {
        if let Some(pinned) = &self.pinned_uid {
            if let Some(dev) = available.iter().find(|d| &d.uid == pinned) {
                let changed = self.active_uid.as_deref() != Some(&dev.uid);
                self.active_uid = Some(dev.uid.clone());
                let evt = changed.then(|| AudioEvent::DeviceAttached {
                    device_uid: dev.uid.clone(),
                    display_name: dev.display_name.clone(),
                    sample_rate: TARGET_SAMPLE_RATE,
                });
                return Some((dev.clone(), evt));
            }

            // Pinned mic missing -> try ordered fallbacks, then system default non-Bluetooth mic.
            for fb in &self.fallback_uids {
                if let Some(dev) = available.iter().find(|d| &d.uid == fb) {
                    let changed = self.active_uid.as_deref() != Some(&dev.uid);
                    self.active_uid = Some(dev.uid.clone());
                    let evt = changed.then(|| AudioEvent::DeviceFallback {
                        missing_uid: pinned.clone(),
                        active_uid: dev.uid.clone(),
                    });
                    return Some((dev.clone(), evt));
                }
            }
        }

        if let Some(dev) = available.iter().find(|d| d.is_default).or_else(|| available.first()) {
            let evt = if let Some(pinned) = &self.pinned_uid {
                if self.active_uid.as_deref() != Some(&dev.uid) {
                    Some(AudioEvent::DeviceFallback {
                        missing_uid: pinned.clone(),
                        active_uid: dev.uid.clone(),
                    })
                } else {
                    None
                }
            } else if self.active_uid.as_deref() != Some(&dev.uid) {
                Some(AudioEvent::DeviceAttached {
                    device_uid: dev.uid.clone(),
                    display_name: dev.display_name.clone(),
                    sample_rate: TARGET_SAMPLE_RATE,
                })
            } else {
                None
            };
            self.active_uid = Some(dev.uid.clone());
            return Some((dev.clone(), evt));
        }

        self.active_uid = None;
        None
    }
}

/// Pluggable Voice Activity Detector (`SPEC-01`).
pub trait VadDetector: Send {
    fn speech_probability(&mut self, frame_512: &[f32]) -> f32;
    /// Live-applies runtime VAD floor/SNR tuning parameters (`SPEC-07`).
    fn apply_tuning(&mut self, _tuning: &RuntimeAudioTuning) {}
}

/// Ultra-low-power two-stage acoustic VAD (Stage 0 absolute + adaptive room noise floor
/// gate + Stage 1 voiced-band SNR & zero-crossing contour) running in nanoseconds with
/// zero heap allocations. Prevents room hum / HVAC from waking the STT GPU (`SPEC-01`).
pub struct EnergySpectralVad {
    noise_floor_rms: f32,
    initialized: bool,
    floor_rms: f32,
    snr_min: f32,
}

impl Default for EnergySpectralVad {
    fn default() -> Self {
        Self {
            noise_floor_rms: 0.006,
            initialized: false,
            floor_rms: 0.012,
            snr_min: 3.0,
        }
    }
}

impl EnergySpectralVad {
    /// Constructs a detector initialized with runtime-tunable floor & SNR settings.
    pub fn from_tuning(tuning: &RuntimeAudioTuning) -> Self {
        let mut vad = Self::default();
        vad.apply_tuning(tuning);
        vad
    }
}

impl VadDetector for EnergySpectralVad {
    fn apply_tuning(&mut self, tuning: &RuntimeAudioTuning) {
        let clean = tuning.sanitized();
        self.floor_rms = clean.vad_floor_rms;
        self.snr_min = clean.vad_snr_min;
        let floor_cap = (self.floor_rms * 0.25).clamp(0.001, 0.003);
        self.noise_floor_rms = self.noise_floor_rms.clamp(floor_cap, self.floor_rms * 0.5);
    }

    fn speech_probability(&mut self, frame: &[f32]) -> f32 {
        if frame.is_empty() {
            return 0.0;
        }
        let sum_sq: f32 = frame.iter().map(|s| s * s).sum();
        let rms = (sum_sq / frame.len() as f32).sqrt();
        let floor_cap = (self.floor_rms * 0.25).clamp(0.001, 0.003);

        if !self.initialized {
            self.noise_floor_rms = rms.clamp(floor_cap, 0.025);
            self.initialized = true;
        }

        // Stage 0: Absolute floor gate (default 0.012 ≈ -38.4 dBFS). Quiet room hum never wakes STT/GPU.
        if rms < self.floor_rms {
            // Fast downward adaptation, gentle upward adaptation to track room noise cleanly.
            let alpha = if rms < self.noise_floor_rms { 0.05 } else { 0.01 };
            self.noise_floor_rms =
                ((1.0 - alpha) * self.noise_floor_rms + alpha * rms).max(floor_cap);
            return 0.02;
        }

        // Compute zero-crossing rate to reject broadband clicks/hiss.
        let mut zero_crossings = 0usize;
        let mut prev = frame[0];
        for &sample in &frame[1..] {
            if (sample >= 0.0 && prev < 0.0) || (sample < 0.0 && prev >= 0.0) {
                zero_crossings += 1;
            }
            prev = sample;
        }
        let zcr = zero_crossings as f32 / frame.len() as f32;

        // Human voiced speech at 16 kHz typically falls in ZCR 0.012..0.28.
        let zcr_weight = if (0.012..=0.28).contains(&zcr) {
            1.0
        } else {
            0.25
        };

        let snr = (rms / self.noise_floor_rms.max(floor_cap)).min(40.0);
        if snr < self.snr_min {
            self.noise_floor_rms = (0.985 * self.noise_floor_rms + 0.015 * rms).min(0.03);
            return 0.05;
        }
        let snr_knee = (self.snr_min - 0.2).max(1.0);
        let snr_span = (self.snr_min * (5.5 / 3.0)).max(2.0);
        let raw_prob = ((snr - snr_knee) / snr_span).clamp(0.0, 1.0) * zcr_weight;
        raw_prob.clamp(0.0, 0.99)
    }
}

/// Encodes mono 16 kHz PCM into compact Opus-in-Ogg `.ogg` files via atomic `.tmp` rename (`ADR-003`).
pub struct OpusSegmentArchiver {
    audio_root: PathBuf,
    bitrate_bps: i32,
}

impl OpusSegmentArchiver {
    pub fn new(audio_root: PathBuf, bitrate_bps: i32) -> Self {
        Self {
            audio_root,
            bitrate_bps,
        }
    }

    pub fn write_segment(
        &self,
        utterance_id: &UtteranceId,
        started_at_ms: i64,
        pcm_16k: &[f32],
    ) -> Result<PathBuf> {
        let dt = Utc
            .timestamp_millis_opt(started_at_ms)
            .single()
            .unwrap_or_else(Utc::now);
        let day_dir = self.audio_root.join(dt.format("%Y-%m-%d").to_string());
        std::fs::create_dir_all(&day_dir)?;

        let final_path = day_dir.join(format!("seg_{}_{}.ogg", started_at_ms, utterance_id));
        let tmp_path = day_dir.join(format!("seg_{}_{}.ogg.tmp", started_at_ms, utterance_id));

        {
            let file = File::create(&tmp_path)
                .with_context(|| format!("creating temp ogg {}", tmp_path.display()))?;
            let mut ogg_writer = PacketWriter::new(BufWriter::new(file));
            let serial: u32 = 0x4D49_4D52; // "MIMR"

            // RFC 7845 OpusHead header (19 bytes, mono, 16 kHz input, 48 kHz granule scale).
            let mut opus_head = Vec::with_capacity(19);
            opus_head.extend_from_slice(b"OpusHead");
            opus_head.push(1); // version
            opus_head.push(1); // channels = 1
            opus_head.extend_from_slice(&312u16.to_le_bytes()); // pre-skip
            opus_head.extend_from_slice(&TARGET_SAMPLE_RATE.to_le_bytes());
            opus_head.extend_from_slice(&0i16.to_le_bytes()); // output gain
            opus_head.push(0); // channel mapping family
            ogg_writer.write_packet(opus_head, serial, PacketWriteEndInfo::EndPage, 0)?;

            // RFC 7845 OpusTags header.
            let vendor = b"mimir-audio";
            let mut opus_tags = Vec::with_capacity(16 + vendor.len());
            opus_tags.extend_from_slice(b"OpusTags");
            opus_tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
            opus_tags.extend_from_slice(vendor);
            opus_tags.extend_from_slice(&0u32.to_le_bytes());
            ogg_writer.write_packet(opus_tags, serial, PacketWriteEndInfo::EndPage, 0)?;

            let mut encoder = Encoder::new(TARGET_SAMPLE_RATE, Channels::Mono, Application::Voip)
                .context("initializing libopus VoIP encoder")?;
            encoder
                .set_bitrate(Bitrate::Bits(self.bitrate_bps.clamp(12_000, 48_000)))
                .ok();

            // 20 ms Opus frame @ 16 kHz = 320 samples (960 @ 48 kHz granule position per RFC 7845).
            const OPUS_FRAME_SAMPLES: usize = 320;
            let mut packet_buf = vec![0u8; 1024];
            let mut frame_buf = [0.0f32; OPUS_FRAME_SAMPLES];
            let total_chunks = pcm_16k.chunks(OPUS_FRAME_SAMPLES).len().max(1);
            let mut granule_pos: u64 = 0;

            for (idx, chunk) in pcm_16k.chunks(OPUS_FRAME_SAMPLES).enumerate() {
                frame_buf.fill(0.0);
                frame_buf[..chunk.len()].copy_from_slice(chunk);
                let len = encoder
                    .encode_float(&frame_buf, &mut packet_buf)
                    .context("encoding Opus frame")?;
                granule_pos += 960;
                let end_info = if idx + 1 == total_chunks {
                    PacketWriteEndInfo::EndStream
                } else {
                    PacketWriteEndInfo::NormalPacket
                };
                ogg_writer.write_packet(packet_buf[..len].to_vec(), serial, end_info, granule_pos)?;
            }
        }

        std::fs::rename(&tmp_path, &final_path)?;
        Ok(final_path)
    }
}

/// Stateful VAD-gated speech segmenter with 3-second pre-roll (`AC-002`, `AC-003`, `AC-033`).
pub struct SpeechSegmentPipeline {
    cfg: AudioConfig,
    vad: Box<dyn VadDetector>,
    archiver: Option<OpusSegmentArchiver>,
    store: MimirStore,
    bus: EventBus,
    pre_roll: VecDeque<f32>,
    pre_roll_capacity: usize,
    staging: VecDeque<f32>,
    active_utterance: Option<ActiveUtteranceState>,
    consecutive_voiced_frames: u32,
    last_telemetry_ms: i64,
    last_telemetry_silent: bool,
    // v1.1 Stage-1 `earshot` micro-VAD cascade (`REQ-AUD-07`).
    stage1: CascadeGate,
    wake_notify: AudioWakeNotify,
}

/// Stage-1 cascade state: the `earshot` micro-VAD gate that withholds frames
/// (and all downstream VAD/segmenter/bus work) while asleep, replaying them
/// losslessly on wake (`REQ-AUD-07`, `AC-053`).
struct CascadeGate {
    enabled: bool,
    awake: bool,
    earshot: earshot::Detector,
    /// Consecutive voice-classified 16 ms earshot halves.
    voice_run_halves: u32,
    /// Consecutive 32 ms frames at/above the energy failsafe RMS.
    energy_run_frames: u32,
    /// Energy failsafe RMS threshold (tracks runtime `vad_floor_rms` when lowered).
    energy_wake_rms: f32,
    /// Consecutive quiet milliseconds while awake (drives re-arm).
    quiet_run_ms: u32,
    /// `(frame, now)` pairs withheld while asleep (drop-oldest at cap).
    backlog: VecDeque<WithheldFrame>,
    s1: Stage1CascadeCounters,
}

struct WithheldFrame {
    frame: [f32; VAD_FRAME_SAMPLES],
    now_ms: i64,
}

impl CascadeGate {
    fn new() -> Self {
        Self {
            enabled: true,
            awake: false,
            earshot: earshot::Detector::default(),
            voice_run_halves: 0,
            energy_run_frames: 0,
            energy_wake_rms: STAGE1_ENERGY_WAKE_RMS,
            quiet_run_ms: 0,
            backlog: VecDeque::with_capacity(STAGE1_BACKLOG_CAP_FRAMES),
            s1: Stage1CascadeCounters::default(),
        }
    }

    /// Frame RMS (mean-square then sqrt) over a 512-sample frame.
    fn frame_rms(frame: &[f32; VAD_FRAME_SAMPLES]) -> f32 {
        (frame.iter().map(|s| s * s).sum::<f32>() / VAD_FRAME_SAMPLES as f32).sqrt()
    }

    /// Observes one arriving frame while asleep. Returns the wake reason when
    /// the cascade should wake *before* this frame is processed.
    ///
    /// Both wake paths require `>= 120 ms` of sustained evidence:
    /// - `earshot`: `>= 8` consecutive voice-classified 16 ms halves;
    /// - energy failsafe: `>= 4` consecutive 32 ms frames at/above the
    ///   segmenter VAD's own hard voiced gate (0.012 RMS). Any 5 consecutive
    ///   voiced-classified frames necessarily include 5 consecutive
    ///   `>= 0.012` RMS frames, so the failsafe always fires strictly before
    ///   the segmenter's 5-consecutive-frame start rule and the replayed
    ///   backlog can never contain a segment start.
    fn observe_asleep(&mut self, frame: &[f32; VAD_FRAME_SAMPLES]) -> Option<Stage1Wake> {
        // Stage-1 `earshot` micro-VAD over 256-sample (16 ms) halves.
        for half in frame.as_chunks::<STAGE1_EARSHOT_FRAME_SAMPLES>().0 {
            if self.earshot.predict(*half).is_voice() {
                self.voice_run_halves += 1;
                if self.voice_run_halves >= STAGE1_WAKE_SUSTAINED_HALVES {
                    return Some(Stage1Wake::Earshot);
                }
            } else {
                self.voice_run_halves = 0;
            }
        }
        if CascadeGate::frame_rms(frame) >= self.energy_wake_rms {
            self.energy_run_frames += 1;
            if self.energy_run_frames >= STAGE1_ENERGY_WAKE_FRAMES {
                return Some(Stage1Wake::Energy);
            }
        } else {
            self.energy_run_frames = 0;
        }
        None
    }

    /// Observes one processed frame while awake; re-arms (falls asleep) after
    /// [`STAGE1_SLEEP_AFTER_MS`] of unvoiced, sub-failsafe quiet with no
    /// active utterance. The earshot detector is fed every awake frame so its
    /// state stays continuous across wake/sleep transitions.
    fn observe_awake(&mut self, frame: &[f32; VAD_FRAME_SAMPLES], active: bool) {
        let mut earshot_voice = false;
        for half in frame.as_chunks::<STAGE1_EARSHOT_FRAME_SAMPLES>().0 {
            if self.earshot.predict(*half).is_voice() {
                earshot_voice = true;
            }
        }
        if active
            || earshot_voice
            || CascadeGate::frame_rms(frame) >= self.energy_wake_rms
        {
            self.quiet_run_ms = 0;
            return;
        }
        self.quiet_run_ms += VAD_FRAME_MS as u32;
        if self.quiet_run_ms >= STAGE1_SLEEP_AFTER_MS {
            self.quiet_run_ms = 0;
            self.voice_run_halves = 0;
            self.energy_run_frames = 0;
            self.awake = false;
            self.s1.sleep_transitions += 1;
        }
    }

    /// Withholds one frame while asleep (drop-oldest past the backlog cap).
    fn withhold(&mut self, frame: &[f32; VAD_FRAME_SAMPLES], now_ms: i64) {
        self.s1.frames_withheld += 1;
        if self.backlog.len() >= STAGE1_BACKLOG_CAP_FRAMES {
            self.backlog.pop_front();
            self.s1.backlog_dropped_frames += 1;
        }
        self.backlog.push_back(WithheldFrame {
            frame: *frame,
            now_ms,
        });
    }
}

/// Why the Stage-1 cascade woke.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage1Wake {
    /// Sustained `earshot` voice activity (`REQ-AUD-07` primary path).
    Earshot,
    /// Sustained energy at/above the segmenter VAD's hard voiced gate
    /// (conservative failsafe so loud sustained audio always reaches the
    /// segmenter, mirroring v1.0 behavior).
    Energy,
}

struct ActiveUtteranceState {
    id: UtteranceId,
    started_at_ms: i64,
    pcm_accum: Vec<f32>,
    seq: u32,
    silence_ms: u32,
}

#[derive(Clone, Debug)]
pub struct CompletedSegment {
    pub utterance_id: UtteranceId,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub pcm_16k: Arc<[f32]>,
    pub audio_path: Option<PathBuf>,
}

impl SpeechSegmentPipeline {
    pub fn new(
        cfg: AudioConfig,
        audio_dir: Option<PathBuf>,
        vad: Box<dyn VadDetector>,
        store: MimirStore,
        bus: EventBus,
    ) -> Self {
        let pre_roll_capacity =
            ((cfg.pre_roll_ms as usize) * (TARGET_SAMPLE_RATE as usize)) / 1_000;
        let archiver = audio_dir.map(|dir| OpusSegmentArchiver::new(dir, cfg.opus_bitrate_bps));
        let mut stage1 = CascadeGate::new();
        stage1.energy_wake_rms = cfg.vad_floor_rms.clamp(0.002, STAGE1_ENERGY_WAKE_RMS);
        Self {
            cfg,
            vad,
            archiver,
            store,
            bus,
            pre_roll: VecDeque::with_capacity(pre_roll_capacity + VAD_FRAME_SAMPLES),
            pre_roll_capacity,
            staging: VecDeque::with_capacity(VAD_FRAME_SAMPLES * 4),
            active_utterance: None,
            consecutive_voiced_frames: 0,
            last_telemetry_ms: 0,
            last_telemetry_silent: false,
            stage1,
            wake_notify: AudioWakeNotify::default(),
        }
    }

    /// Live-applies runtime VAD, hysteresis, onset debounce, and hangover
    /// endpointing settings without restarting capture (`SPEC-07`).
    pub fn apply_runtime_tuning(&mut self, tuning: &RuntimeAudioTuning) {
        let clean = tuning.sanitized();
        self.cfg.vad_floor_rms = clean.vad_floor_rms;
        self.cfg.vad_snr_min = clean.vad_snr_min;
        self.cfg.speech_start_threshold = clean.speech_start_threshold;
        self.cfg.speech_end_threshold = clean.speech_end_threshold;
        self.cfg.speech_start_frames = clean.speech_start_frames;
        self.cfg.hangover_silence_ms = clean.hangover_silence_ms;
        self.stage1.energy_wake_rms = clean.vad_floor_rms.min(STAGE1_ENERGY_WAKE_RMS);
        self.vad.apply_tuning(&clean);
    }

    /// Edge wakeup handle fired on Stage-1 asleep->awake transitions
    /// (`REQ-AUD-07`). Idle workers `await` this instead of polling; with no
    /// listener it is a no-op (never a bus event, so steady-silence wakeup
    /// accounting stays at exactly `0`).
    pub fn wake_notify(&self) -> AudioWakeNotify {
        self.wake_notify.clone()
    }

    /// Enable/disable the Stage-1 `earshot` gate (`false` restores the exact
    /// v1.0 always-awake behavior; used for A/B verification). Disabling also
    /// delivers any currently withheld frames on the next push.
    pub fn set_stage1_enabled(&mut self, enabled: bool) {
        if self.stage1.enabled && !enabled {
            // Drain the backlog through the normal path first so no withheld
            // frame is lost when the gate is turned off mid-stream.
            let backlog = std::mem::take(&mut self.stage1.backlog);
            for wf in backlog {
                let mut sink = Vec::new();
                let _ = self.process_frame(&wf.frame, wf.now_ms, &mut sink);
            }
        }
        self.stage1.enabled = enabled;
        self.stage1.awake = self.stage1.awake || !enabled;
    }

    /// Whether the Stage-1 cascade is currently awake (processing frames
    /// through the segmenter) or asleep (withholding until voice onset).
    pub fn is_stage1_awake(&self) -> bool {
        !self.stage1.enabled || self.stage1.awake
    }

    /// Stage-1 cascade counters (`SPEC-12`).
    pub fn stage1_telemetry(&self) -> Stage1CascadeCounters {
        self.stage1.s1
    }

    /// Returns `true` while an active speech segment is being accumulated.
    pub fn is_speech_active(&self) -> bool {
        self.active_utterance.is_some()
    }

    /// Feed arbitrary-sized 16 kHz mono PCM chunks; returns any utterances finalized on this step.
    pub fn push_samples(&mut self, samples_16k: &[f32], mut now_ms: i64) -> Result<Vec<CompletedSegment>> {
        if self.bus.is_privacy_paused() {
            return Ok(Vec::new());
        }

        self.staging.extend(samples_16k.iter().copied());
        let mut completed = Vec::new();

        while self.staging.len() >= VAD_FRAME_SAMPLES {
            // Bulk slice copy of the next 512-sample frame (identical bytes
            // to a per-sample pop loop, ~50x cheaper at 16 kHz).
            let mut frame = [0.0f32; VAD_FRAME_SAMPLES];
            {
                let (front, back) = self.staging.as_slices();
                let n = front.len().min(VAD_FRAME_SAMPLES);
                frame[..n].copy_from_slice(&front[..n]);
                frame[n..].copy_from_slice(&back[..VAD_FRAME_SAMPLES - n]);
            }
            self.staging.drain(..VAD_FRAME_SAMPLES);

            // v1.1 Stage-1 `earshot` gate: while asleep, withhold the frame
            // (and all VAD/segmenter/bus work) until voice-like energy
            // sustains >= 120 ms, then replay the backlog losslessly.
            if self.stage1.enabled && !self.stage1.awake {
                match self.stage1.observe_asleep(&frame) {
                    Some(reason) => self.cascade_wake(reason, &mut completed)?,
                    None => {
                        self.stage1.withhold(&frame, now_ms);
                        now_ms += VAD_FRAME_MS;
                        continue;
                    }
                }
            }

            self.process_frame(&frame, now_ms, &mut completed)?;

            if self.stage1.enabled && self.stage1.awake {
                let active = self.active_utterance.is_some();
                self.stage1.observe_awake(&frame, active);
            }

            now_ms += VAD_FRAME_MS;
        }

        Ok(completed)
    }

    /// Wakes the Stage-1 cascade: fires the [`AudioWakeNotify`] edge wakeup
    /// and replays every withheld frame through the normal processing path in
    /// original order (identical frame diet, timestamps, VAD state, pre-roll
    /// and segmenter state — so downstream behavior is bit-identical to v1.0).
    fn cascade_wake(&mut self, reason: Stage1Wake, completed: &mut Vec<CompletedSegment>) -> Result<()> {
        self.stage1.awake = true;
        self.stage1.s1.wakeups += 1;
        match reason {
            Stage1Wake::Earshot => self.stage1.s1.wakeups_earshot += 1,
            Stage1Wake::Energy => self.stage1.s1.wakeups_energy += 1,
        }
        self.wake_notify.notify_one();
        while let Some(wf) = self.stage1.backlog.pop_front() {
            self.process_frame(&wf.frame, wf.now_ms, completed)?;
        }
        Ok(())
    }

    /// The v1.0 per-frame processing core (VAD -> pre-roll -> segmenter ->
    /// bus events), extracted verbatim so the awake path and the Stage-1
    /// backlog replay share one identical code path.
    fn process_frame(
        &mut self,
        frame: &[f32; VAD_FRAME_SAMPLES],
        now_ms: i64,
        completed: &mut Vec<CompletedSegment>,
    ) -> Result<()> {
        let prob = self.vad.speech_probability(frame);
        let rms = frame_rms_db(frame);

        // Throttled telemetry emitted ONLY when Popover UI is open, capped at <= 10 Hz,
        // and suppressed once bars have settled to silence (`REQ-AUD-05`, `AC-026`).
        if self.bus.is_ui_visible() && (now_ms - self.last_telemetry_ms >= 100) {
            let is_silent_bar = rms < -48.0 && self.active_utterance.is_none();
            if !(is_silent_bar && self.last_telemetry_silent) {
                self.last_telemetry_ms = now_ms;
                self.last_telemetry_silent = is_silent_bar;
                self.bus.publish(MimirEvent::Audio(AudioEvent::Telemetry {
                    rms_db: rms,
                    vad_probability: prob,
                    is_speech: self.active_utterance.is_some(),
                }));
            }
        }

        if self.active_utterance.is_none() {
            // Maintain 3.0s circular pre-roll buffer (`AC-003`).
            for &s in frame {
                if self.pre_roll.len() >= self.pre_roll_capacity {
                    self.pre_roll.pop_front();
                }
                self.pre_roll.push_back(s);
            }

            if prob >= self.cfg.speech_start_threshold {
                self.consecutive_voiced_frames += 1;
                // Require N consecutive voiced frames (default 5 = 160 ms) to reject brief desk taps / clicks.
                let min_start_frames = self.cfg.speech_start_frames.clamp(2, 15);
                if self.consecutive_voiced_frames >= min_start_frames {
                    let utt_id = UtteranceId::new();
                    let pre_roll_ms =
                        (self.pre_roll.len() as i64 * 1_000) / i64::from(TARGET_SAMPLE_RATE);
                    let started_at_ms = (now_ms - pre_roll_ms).max(0);
                    let mut pcm_accum = Vec::with_capacity(self.pre_roll.len() + 16_000 * 4);
                    pcm_accum.extend(self.pre_roll.iter().copied());

                    self.bus.publish(MimirEvent::Audio(AudioEvent::SpeechStarted {
                        utterance_id: utt_id.clone(),
                        started_at_ms,
                    }));

                    let chunk_arc: Arc<[f32]> = Arc::from(pcm_accum.as_slice());
                    self.bus.publish(MimirEvent::Audio(AudioEvent::AudioFrameChunk {
                        utterance_id: utt_id.clone(),
                        seq: 0,
                        pcm_16k: chunk_arc,
                        timestamp_ms: now_ms,
                    }));

                    self.active_utterance = Some(ActiveUtteranceState {
                        id: utt_id,
                        started_at_ms,
                        pcm_accum,
                        seq: 1,
                        silence_ms: 0,
                    });
                    self.consecutive_voiced_frames = 0;
                }
            } else {
                self.consecutive_voiced_frames = 0;
            }
        } else if let Some(mut state) = self.active_utterance.take() {
            state.pcm_accum.extend_from_slice(frame);
            let frame_arc: Arc<[f32]> = Arc::from(&frame[..]);
            self.bus.publish(MimirEvent::Audio(AudioEvent::AudioFrameChunk {
                utterance_id: state.id.clone(),
                seq: state.seq,
                pcm_16k: frame_arc,
                timestamp_ms: now_ms,
            }));
            state.seq += 1;

            if prob < self.cfg.speech_end_threshold {
                state.silence_ms += VAD_FRAME_MS as u32;
            } else {
                state.silence_ms = 0;
            }

            let elapsed_ms =
                ((state.pcm_accum.len() as u64 * 1_000) / u64::from(TARGET_SAMPLE_RATE)) as u32;

            if state.silence_ms >= self.cfg.hangover_silence_ms
                || elapsed_ms >= self.cfg.max_utterance_ms
            {
                let seg = self.finalize_active(state, now_ms)?;
                completed.push(seg);
            } else {
                self.active_utterance = Some(state);
            }
        }

        Ok(())
    }

    pub fn flush(&mut self, now_ms: i64) -> Result<Option<CompletedSegment>> {
        // v1.1: deliver any frames still withheld by the sleeping Stage-1
        // cascade before finalizing, so stream tails are lossless. (A segment
        // can never *start* inside the backlog — the energy failsafe wakes
        // strictly before the segmenter's 5-consecutive start rule — and an
        // open segment blocks sleep, so the replay completes nothing here.)
        if self.stage1.enabled && !self.stage1.awake {
            self.stage1.awake = true;
            let backlog = std::mem::take(&mut self.stage1.backlog);
            for wf in backlog {
                let mut sink = Vec::new();
                self.process_frame(&wf.frame, wf.now_ms, &mut sink)?;
                debug_assert!(
                    sink.is_empty(),
                    "Stage-1 backlog replay finalized a segment; replay invariant violated"
                );
                let _ = sink;
            }
        }
        if let Some(state) = self.active_utterance.take() {
            Ok(Some(self.finalize_active(state, now_ms)?))
        } else {
            Ok(None)
        }
    }

    fn finalize_active(&mut self, state: ActiveUtteranceState, ended_at_ms: i64) -> Result<CompletedSegment> {
        let duration_ms =
            ((state.pcm_accum.len() as u64 * 1_000) / u64::from(TARGET_SAMPLE_RATE)) as u32;

        let audio_path = match (&self.archiver, self.cfg.recording_mode) {
            (Some(archiver), RecordingMode::VadGatedOpus | RecordingMode::ContinuousOpus) => {
                Some(archiver.write_segment(&state.id, state.started_at_ms, &state.pcm_accum)?)
            }
            _ => None,
        };

        self.store.record_audio_segment(
            &state.id,
            audio_path.as_deref(),
            state.started_at_ms,
            ended_at_ms,
            duration_ms,
        )?;

        self.bus.publish(MimirEvent::Audio(AudioEvent::SpeechEnded {
            utterance_id: state.id.clone(),
            started_at_ms: state.started_at_ms,
            ended_at_ms,
            audio_path: audio_path.clone(),
            duration_ms,
        }));

        Ok(CompletedSegment {
            utterance_id: state.id,
            started_at_ms: state.started_at_ms,
            ended_at_ms,
            pcm_16k: Arc::from(state.pcm_accum.into_boxed_slice()),
            audio_path,
        })
    }

    /// Immediate `.ogg` scrub triggered by `mimir-guard` (`SPEC-11`, `AC-033`).
    pub fn scrub_utterance_audio(&self, utterance_id: &UtteranceId) -> Result<Option<PathBuf>> {
        let path_opt = self.store.mark_audio_segment_scrubbed(utterance_id)?;
        if let Some(ref path) = path_opt {
            if path.exists() {
                std::fs::remove_file(path)
                    .with_context(|| format!("unlinking secret audio {}", path.display()))?;
            }
        }
        self.bus
            .publish(MimirEvent::Audio(AudioEvent::AudioSegmentScrubbed {
                utterance_id: utterance_id.clone(),
                unlinked_path: path_opt.clone(),
            }));
        Ok(path_opt)
    }

    pub fn prune_expired_segments(&self, now_ms: i64) -> Result<usize> {
        let retention_ms = i64::from(self.cfg.audio_retention_days) * 86_400_000;
        let cutoff = now_ms - retention_ms;
        let expired = self.store.expired_audio_segments(cutoff)?;
        let mut count = 0;
        for (utt_id, path) in expired {
            if path.exists() {
                let _ = std::fs::remove_file(&path);
            }
            self.store.remove_audio_segment_row(&utt_id)?;
            count += 1;
        }
        Ok(count)
    }
}

fn frame_rms_db(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return -96.0;
    }
    let mean_sq = frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32;
    let rms = mean_sq.sqrt().max(1e-5);
    (20.0 * rms.log10()).clamp(-96.0, 0.0)
}

/// Zero-allocation-per-chunk stateful mono resampler targeting 16 kHz.
///
/// Uses an ultra-fast 3:1 low-pass decimation path for macOS CoreAudio's standard
/// 48 kHz streams (0 FFTs, 0 heap allocations) and reuses a single `FftFixedIn`
/// instance for non-integer rates like 44.1 kHz.
///
/// v1.1 Stage 0 (`REQ-AUD-06`, `AC-052`): raw-rate capture chunks whose
/// integer/SIMD mean-square energy falls below `-42 dBFS` bypass all decimation
/// work entirely and land in a 3-second raw-rate circular pre-roll ring
/// (drop-oldest, counted in telemetry). On the first above-threshold chunk the
/// ring is retroactively flushed through the decimator *in order* before the
/// triggering chunk, so the emitted 16 kHz sample stream is byte-identical to
/// an ungated resampler fed the same raw sequence. A chunk smaller than the
/// largest chunk seen so far marks a stream discontinuity (end-of-unit in the
/// replay drivers, a partial ring pop in production) and flushes the ring
/// losslessly so unit tails are never truncated.
pub struct StreamingResampler {
    source_rate: u32,
    decim_rem: Vec<f32>,
    fft: Option<FftFixedIn<f32>>,
    fft_rem: Vec<f32>,
    // v1.1 Stage-0 pre-resampler noise-floor gate (`REQ-AUD-06`).
    stage0_enabled: bool,
    gate_ring: Vec<f32>,
    gate_ring_start: usize,
    gate_ring_cap: usize,
    max_chunk_len: usize,
    s0: Stage0CascadeCounters,
}

impl StreamingResampler {
    pub fn new(source_rate: u32) -> Result<Self> {
        let is_exact_int_factor = source_rate >= TARGET_SAMPLE_RATE
            && source_rate.is_multiple_of(TARGET_SAMPLE_RATE);
        let fft = if source_rate == TARGET_SAMPLE_RATE || is_exact_int_factor {
            None
        } else {
            Some(FftFixedIn::<f32>::new(
                source_rate as usize,
                TARGET_SAMPLE_RATE as usize,
                1024,
                2,
                1,
            )?)
        };
        let gate_ring_cap = STAGE0_PRE_ROLL_SECS * source_rate as usize;
        // `cap + compact threshold` so the drop-oldest ring never reallocates:
        // physical length peaks there just before compaction.
        let gate_ring_alloc = gate_ring_cap + STAGE0_RING_COMPACT_THRESHOLD;
        Ok(Self {
            source_rate,
            decim_rem: Vec::with_capacity(64),
            fft,
            fft_rem: Vec::with_capacity(2048),
            stage0_enabled: true,
            gate_ring: Vec::with_capacity(gate_ring_alloc),
            gate_ring_start: 0,
            gate_ring_cap,
            max_chunk_len: 0,
            s0: Stage0CascadeCounters::default(),
        })
    }

    pub fn source_rate(&self) -> u32 {
        self.source_rate
    }

    /// Enable/disable the Stage-0 pre-resampler gate (`false` restores the
    /// exact v1.0 always-resample behavior; used for A/B verification).
    pub fn set_stage0_enabled(&mut self, enabled: bool) {
        self.stage0_enabled = enabled;
        if !enabled {
            self.gate_ring.clear();
            self.gate_ring_start = 0;
        }
    }

    /// Stage-0 cascade counters (`SPEC-12`).
    pub fn stage0_telemetry(&self) -> Stage0CascadeCounters {
        self.s0
    }

    /// Resamples `input` into `out` (cleared first, reusing caller's buffer capacity).
    pub fn process_into(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<()> {
        out.clear();
        if input.is_empty() {
            return Ok(());
        }
        if self.stage0_enabled {
            let n = input.len();
            // A chunk smaller than the largest seen so far signals a stream
            // discontinuity (end-of-unit / partial ring pop).
            let short_chunk = n < self.max_chunk_len;
            if n > self.max_chunk_len {
                self.max_chunk_len = n;
            }
            // Integer/SIMD mean-square floor gate: ~-42 dBFS (`REQ-AUD-06`).
            // Auto-vectorizes to a single mul+sum pass; no heap allocation.
            let mean_sq = input.iter().map(|s| s * s).sum::<f32>() / n as f32;
            if mean_sq < STAGE0_NOISE_FLOOR_MEAN_SQ {
                self.s0.gated_chunks += 1;
                self.ring_raw(input);
                if short_chunk {
                    // Discontinuity: retroactively resample the pre-roll so
                    // unit tails are delivered losslessly (`AC-052`).
                    self.flush_gate_ring(out)?;
                }
                return Ok(());
            }
            // Voice onset: retroactively resample the 3 s pre-roll in order
            // before this chunk (byte-identical output stream).
            self.flush_gate_ring(out)?;
            self.s0.passed_samples += n as u64;
            self.resample_inner(input, out)?;
            return Ok(());
        }
        self.s0.passed_samples += input.len() as u64;
        self.resample_inner(input, out)
    }

    /// Appends a raw chunk to the 3 s circular pre-roll ring (drop-oldest).
    ///
    /// Bulk slice operations only (one branch + one `memcpy` per chunk in
    /// steady silence): the ring's live window always ends up holding exactly
    /// the newest `<= cap` samples, byte-identical to a per-sample
    /// drop-oldest/push loop but ~50x cheaper at 48 kHz.
    fn ring_raw(&mut self, input: &[f32]) {
        let n = input.len();
        if n >= self.gate_ring_cap {
            // The chunk alone fills the ring: keep only its newest `cap`
            // samples (drop-oldest equivalence for oversized chunks).
            let keep_from = n - self.gate_ring_cap;
            self.s0.ring_dropped_samples += keep_from as u64;
            self.gate_ring.clear();
            self.gate_ring_start = 0;
            self.gate_ring.extend_from_slice(&input[keep_from..]);
            return;
        }
        let live = self.gate_ring.len() - self.gate_ring_start;
        if live + n > self.gate_ring_cap {
            // Drop-oldest: advance the head by exactly the overflow; compact
            // when the dead prefix grows large (in-place `memmove`, capacity
            // retained, no allocation).
            let drop = live + n - self.gate_ring_cap;
            self.gate_ring_start += drop;
            self.s0.ring_dropped_samples += drop as u64;
            if self.gate_ring_start >= STAGE0_RING_COMPACT_THRESHOLD {
                self.gate_ring.drain(..self.gate_ring_start);
                self.gate_ring_start = 0;
            }
        }
        self.gate_ring.extend_from_slice(input);
    }

    /// Flushes the pre-roll ring through the decimator in original order.
    ///
    /// The ring is temporarily moved out (no allocation) so the raw block can
    /// be borrowed while `resample_inner` takes `&mut self`; the retained
    /// capacity is restored afterwards, keeping the steady-silence path
    /// allocation-free.
    fn flush_gate_ring(&mut self, out: &mut Vec<f32>) -> Result<()> {
        if self.gate_ring_start >= self.gate_ring.len() {
            self.compact_gate_ring();
            return Ok(());
        }
        self.s0.ring_flushes += 1;
        let mut ring = std::mem::take(&mut self.gate_ring);
        let mut pos = std::mem::take(&mut self.gate_ring_start);
        let mut res = Ok(());
        while pos < ring.len() {
            let take = (ring.len() - pos).min(4096);
            if let Err(e) = self.resample_inner(&ring[pos..pos + take], out) {
                res = Err(e);
                break;
            }
            pos += take;
        }
        ring.clear();
        self.gate_ring = ring;
        res
    }

    fn compact_gate_ring(&mut self) {
        if self.gate_ring_start > 0 {
            self.gate_ring.drain(..self.gate_ring_start);
            self.gate_ring_start = 0;
        }
    }

    /// The v1.0 resampling core (16 kHz passthrough / integer decimation /
    /// FFT path). A pure function of the concatenated input sample sequence.
    fn resample_inner(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<()> {
        if self.source_rate == TARGET_SAMPLE_RATE {
            out.extend_from_slice(input);
            return Ok(());
        }
        if self.source_rate > TARGET_SAMPLE_RATE
            && self.source_rate.is_multiple_of(TARGET_SAMPLE_RATE)
        {
            let factor = (self.source_rate / TARGET_SAMPLE_RATE) as usize;
            self.decim_rem.extend_from_slice(input);
            let usable = (self.decim_rem.len() / factor) * factor;
            let inv = 1.0 / (factor as f32);
            for chunk in self.decim_rem[..usable].chunks_exact(factor) {
                let avg = chunk.iter().copied().sum::<f32>() * inv;
                out.push(avg);
            }
            self.decim_rem.drain(..usable);
            return Ok(());
        }
        if let Some(ref mut fft) = self.fft {
            self.fft_rem.extend_from_slice(input);
            while self.fft_rem.len() >= 1024 {
                let block: Vec<f32> = self.fft_rem.drain(..1024).collect();
                let waves = fft.process(&[block], None)?;
                if let Some(ch0) = waves.first() {
                    out.extend_from_slice(ch0);
                }
            }
        }
        Ok(())
    }
}

/// Convenience one-shot resampler for WAV fixtures.
///
/// The Stage-0 gate is disabled here: a one-shot call feeds the whole buffer
/// as a single chunk with no follow-on discontinuity signal to flush the
/// pre-roll ring, so gating would drop quiet WAVs entirely.
pub fn resample_mono_to_16k(input: &[f32], source_rate: u32) -> Result<Vec<f32>> {
    if source_rate == TARGET_SAMPLE_RATE || input.is_empty() {
        return Ok(input.to_vec());
    }
    let mut r = StreamingResampler::new(source_rate)?;
    r.set_stage0_enabled(false);
    let mut out = Vec::with_capacity(
        (input.len() * TARGET_SAMPLE_RATE as usize) / (source_rate as usize) + 64,
    );
    r.process_into(input, &mut out)?;
    Ok(out)
}

/// Enumerate real hardware input devices via `cpal`.
pub fn list_hardware_input_devices() -> Vec<AudioDeviceDescriptor> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .and_then(|d| d.name().ok());
    let mut out = Vec::new();
    if let Ok(devices) = host.input_devices() {
        for dev in devices {
            if let Ok(name) = dev.name() {
                let is_default = default_name.as_deref() == Some(name.as_str());
                out.push(AudioDeviceDescriptor {
                    uid: name.clone(),
                    display_name: name,
                    is_default,
                });
            }
        }
    }
    out
}

/// Lock-free real-time `cpal` capture handle (`REQ-AUD-03`, `REQ-AUD-04`, `AC-004`).
/// Dropping this handle immediately closes the OS audio input stream (extinguishing macOS mic light).
pub struct LiveMicCaptureHandle {
    _stream: cpal::Stream,
    pub sample_rate: u32,
    pub channels: u16,
}

pub fn start_lock_free_mic_stream(
    device_uid: Option<&str>,
    ring_capacity_samples: usize,
) -> Result<(LiveMicCaptureHandle, ringbuf::HeapCons<f32>)> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let host = cpal::default_host();
    let device = if let Some(uid) = device_uid {
        host.input_devices()?
            .find(|d| d.name().ok().as_deref() == Some(uid))
            .or_else(|| host.default_input_device())
    } else {
        host.default_input_device()
    }
    .context("no audio input device available")?;

    let default_cfg = device.default_input_config()?;
    let sample_rate = default_cfg.sample_rate().0;
    let channels = default_cfg.channels();
    let stream_cfg = cpal::StreamConfig {
        channels,
        sample_rate: cpal::SampleRate(sample_rate),
        buffer_size: cpal::BufferSize::Default,
    };

    let rb = HeapRb::<f32>::new(ring_capacity_samples.max(32_000));
    let (mut prod, cons) = rb.split();

    // Real-time audio callback: ZERO heap allocations, ZERO locks, ZERO I/O (`REQ-AUD-03`).
    let ch_usize = usize::from(channels.max(1));
    let stream = device.build_input_stream(
        &stream_cfg,
        move |data: &[f32], _: &cpal::InputCallbackInfo| {
            if ch_usize == 1 {
                let _ = prod.push_slice(data);
            } else {
                for frame in data.chunks(ch_usize) {
                    let mono = frame.iter().copied().sum::<f32>() / (frame.len() as f32);
                    let _ = prod.try_push(mono);
                }
            }
        },
        |err| {
            tracing::warn!("cpal input stream error: {err}");
        },
        None,
    )?;
    stream.play()?;

    Ok((
        LiveMicCaptureHandle {
            _stream: stream,
            sample_rate,
            channels,
        },
        cons,
    ))
}

/// Helper to read a 16 kHz (or resampled) mono WAV file for replay fixtures (`SPEC-09`).
pub fn load_wav_mono_16k(path: &Path) -> Result<Vec<f32>> {
    let mut reader = hound::WavReader::open(path)
        .with_context(|| format!("opening wav {}", path.display()))?;
    let spec = reader.spec();
    let ch = usize::from(spec.channels.max(1));
    let raw_samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .collect::<std::result::Result<Vec<_>, _>>()?,
        hound::SampleFormat::Int => {
            let max_val = (1i64 << (spec.bits_per_sample.saturating_sub(1))) as f32;
            reader
                .samples::<i32>()
                .map(|s| s.map(|v| (v as f32) / max_val))
                .collect::<std::result::Result<Vec<_>, _>>()?
        }
    };
    let mono: Vec<f32> = if ch == 1 {
        raw_samples
    } else {
        raw_samples
            .chunks(ch)
            .map(|fr| fr.iter().sum::<f32>() / (fr.len() as f32))
            .collect()
    };
    resample_mono_to_16k(&mono, spec.sample_rate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;
    use tempfile::tempdir;

    // ---------------- v1.1 cascade test helpers ----------------

    /// Deterministic LCG noise (fixed seed; corpus-independent).
    fn lcg_noise(seed: u32, n: usize, amp: f32) -> Vec<f32> {
        let mut rng = seed;
        (0..n)
            .map(|_| {
                rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((rng >> 16) as f32 / 65_536.0 - 0.5) * amp
            })
            .collect()
    }

    /// `(started_at_ms, ended_at_ms, pcm)` — comparable segment tuple.
    type SegTuple = (i64, i64, Vec<f32>);

    /// Formant-harmonic voice-like synth. Validated against the `earshot`
    /// micro-VAD (wakes reliably even at bleed-quiet 0.08x amplitude), so
    /// tests do not depend on the fetched eval corpus.
    fn synth_voice(sr: u32, secs: f32, amp: f32) -> Vec<f32> {
        let n = (sr as f32 * secs) as usize;
        (0..n)
            .map(|i| {
                let t = i as f32 / sr as f32;
                let f0 = 140.0 + 8.0 * (2.0 * PI * 0.7 * t).sin();
                let phase = 2.0 * PI * f0 * t;
                let mut s = 0.0f32;
                for h in 1..=12u32 {
                    let fh = f0 * h as f32;
                    let formant = (-(fh - 500.0).abs() / 400.0).exp()
                        + 0.6 * (-(fh - 1500.0).abs() / 500.0).exp();
                    s += (phase * h as f32).sin() * formant / (h as f32).sqrt();
                }
                let am = 0.55 + 0.45 * (2.0 * PI * 3.0 * t).sin();
                amp * am * s
            })
            .collect()
    }

    fn test_pipeline(bus: &EventBus) -> SpeechSegmentPipeline {
        let store = MimirStore::open_in_memory().unwrap();
        SpeechSegmentPipeline::new(
            AudioConfig::default(),
            None,
            Box::new(EnergySpectralVad::default()),
            store,
            bus.clone(),
        )
    }

    fn seg_tuple(s: &CompletedSegment) -> SegTuple {
        (s.started_at_ms, s.ended_at_ms, s.pcm_16k.to_vec())
    }

    // ---------------- Stage 0 (`REQ-AUD-06`, `AC-052`) ----------------

    /// The gated resampler must emit a byte-identical 16 kHz stream to the
    /// v1.0 always-resample path across all three decimation paths
    /// (passthrough, integer decimation, FFT), with the 3 s pre-roll
    /// retroactively resampled on onset and the tail flushed on the
    /// end-of-unit short chunk (`AC-052`: onset preservation is exact).
    #[test]
    fn stage0_preroll_replay_is_byte_identical_ac052() {
        for rate in [16_000u32, 48_000, 44_100] {
            let mut raw: Vec<f32> = Vec::new();
            raw.extend(lcg_noise(42, rate as usize * 5 / 2, 0.002)); // 2.5 s sub-gate lead-in
            raw.extend(synth_voice(rate, 0.5, 0.12)); // onset
            raw.extend(lcg_noise(43, rate as usize * 2 / 5, 0.002)); // 0.4 s gated tail
            raw.extend(lcg_noise(44, 700, 0.002)); // short discontinuity chunk

            let mut off = StreamingResampler::new(rate).unwrap();
            off.set_stage0_enabled(false);
            let mut on = StreamingResampler::new(rate).unwrap();

            let (mut a, mut b) = (Vec::new(), Vec::new());
            let (mut oa, mut ob) = (Vec::new(), Vec::new());
            for c in raw.chunks(1024) {
                off.process_into(c, &mut oa).unwrap();
                a.extend_from_slice(&oa);
                on.process_into(c, &mut ob).unwrap();
                b.extend_from_slice(&ob);
            }
            assert!(!a.is_empty(), "rate {rate}: speech must pass the gate");
            assert_eq!(a, b, "rate {rate}: gated stream must be byte-identical");

            let t = on.stage0_telemetry();
            assert!(t.gated_chunks > 0, "rate {rate}: silence gated");
            assert!(t.ring_flushes >= 2, "rate {rate}: onset + discontinuity flushes");
            assert_eq!(t.ring_dropped_samples, 0, "rate {rate}: no drops under 3 s");
        }
    }

    /// A chunk smaller than the largest seen so far marks end-of-unit and
    /// flushes the pre-roll ring losslessly (`AC-052`).
    #[test]
    fn stage0_short_chunk_flushes_preroll_tail_losslessly() {
        let rate = 48_000u32;
        let quiet = lcg_noise(7, 57 * 1024, 0.002); // 57 full chunks, no short one
        let mut on = StreamingResampler::new(rate).unwrap();
        let mut out = Vec::new();
        let mut total = 0usize;
        for c in quiet.chunks(1024) {
            on.process_into(c, &mut out).unwrap();
            total += out.len();
        }
        assert_eq!(total, 0, "steady silence bypasses the resampler entirely");

        on.process_into(&quiet[..512], &mut out).unwrap();
        assert!(
            out.len() >= (quiet.len() + 512) / 3 - 8,
            "short chunk delivered the whole pre-roll: {}",
            out.len()
        );
        assert_eq!(on.stage0_telemetry().ring_flushes, 1);
    }

    /// Steady silence skips all decimation work; the 3 s ring drops the
    /// oldest samples with exact accounting (`AC-052`).
    #[test]
    fn stage0_steady_silence_skips_all_resampler_work_ac052() {
        let rate = 48_000u32;
        let n_chunks = 2812usize; // ~59.99 s of full 1024-sample chunks
        let quiet = lcg_noise(11, 1024, 0.002);
        let mut on = StreamingResampler::new(rate).unwrap();
        let mut out = Vec::new();
        for _ in 0..n_chunks {
            on.process_into(&quiet, &mut out).unwrap();
            assert!(out.is_empty());
        }
        let t = on.stage0_telemetry();
        assert_eq!(t.gated_chunks as usize, n_chunks);
        assert_eq!(t.ring_flushes, 0);
        assert_eq!(t.passed_samples, 0);
        assert_eq!(
            t.ring_dropped_samples as usize,
            n_chunks * 1024 - STAGE0_PRE_ROLL_SECS * rate as usize
        );
    }

    // ---------------- Stage 1 (`REQ-AUD-07`, `AC-053`) ----------------

    /// Steady room silence: zero cascade wakeups, zero bus events (0 idle
    /// async wakeups/min), zero segments — the withheld backlog caps at 12 s
    /// with drop-oldest accounting, and `flush` delivers the tail without
    /// firing the edge wakeup (`AC-053`).
    #[test]
    fn stage1_steady_silence_zero_wakeups_zero_events_ac053() {
        let bus = EventBus::default();
        let mut rx = bus.subscribe();
        let mut pipe = test_pipeline(&bus);
        let quiet = lcg_noise(21, 16_000 * 60, 0.002); // 60 s room-tone level
        let frames: Vec<&[f32]> = quiet.chunks(512).collect();
        let mut completed = Vec::new();
        for (i, f) in frames.iter().enumerate() {
            let now = 1_000i64 + (i as i64) * VAD_FRAME_MS;
            completed.extend(pipe.push_samples(f, now).unwrap());
        }
        assert!(completed.is_empty());
        assert!(rx.try_recv().is_err(), "no bus events during silence");
        assert!(!pipe.is_stage1_awake());
        let t = pipe.stage1_telemetry();
        assert_eq!(t.wakeups, 0);
        assert_eq!(t.wakeups_earshot, 0);
        assert_eq!(t.wakeups_energy, 0);
        assert_eq!(t.frames_withheld as usize, frames.len());
        assert_eq!(
            t.backlog_dropped_frames as usize,
            frames.len() - STAGE1_BACKLOG_CAP_FRAMES
        );
        assert!(pipe.flush(61_000).unwrap().is_none());
        assert_eq!(pipe.stage1_telemetry().wakeups, 0, "flush must not fire notify");
    }

    /// `earshot` rejects realistic-level non-speech artifacts — HVAC hum,
    /// mouse clicks, keyboard typing bursts, room tone — keeping the cascade
    /// asleep (`AC-053`). All cases stay below the 0.012 RMS energy
    /// failsafe so only the micro-VAD decision matters.
    #[test]
    fn stage1_earshot_rejects_hum_clicks_typing_and_roomtone_ac053() {
        let sr = 16_000f32;
        let hum: Vec<f32> = (0..16_000 * 8)
            .map(|i| 0.0113 * (2.0 * PI * 120.0 * (i as f32 / sr)).sin())
            .collect();
        let mut clicks = vec![0.0f32; 16_000 * 8];
        let mut t = 0usize;
        while t < clicks.len() {
            for k in 0..16 {
                if t + k < clicks.len() {
                    clicks[t + k] = 0.05 * (1.0 - k as f32 / 16.0);
                }
            }
            t += 1_600; // one 1 ms click every 100 ms
        }
        let mut typing = vec![0.0f32; 16_000 * 8];
        let mut rng: u32 = 12345;
        let mut u = 0usize;
        while u < typing.len() {
            for k in 0..80 {
                if u + k < typing.len() {
                    rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    typing[u + k] = ((rng >> 16) as f32 / 65_536.0 - 0.5) * 0.03;
                }
            }
            u += 1_000; // 5 ms bursts every ~62 ms
        }
        let roomtone = lcg_noise(22, 16_000 * 8, 0.002);

        for (name, samples) in [
            ("hum", &hum[..]),
            ("clicks", &clicks[..]),
            ("typing", &typing[..]),
            ("roomtone", &roomtone[..]),
        ] {
            let bus = EventBus::default();
            let mut pipe = test_pipeline(&bus);
            for (i, f) in samples.chunks(512).enumerate() {
                pipe.push_samples(f, 1_000 + i as i64 * VAD_FRAME_MS).unwrap();
            }
            let t = pipe.stage1_telemetry();
            assert_eq!(t.wakeups, 0, "{name}: earshot must reject this artifact");
            assert!(!pipe.is_stage1_awake(), "{name}: cascade must stay asleep");
        }
    }

    /// Loud sustained tones (the harness' synthetic 190 Hz sine fixtures)
    /// wake the cascade through the conservative energy failsafe — strictly
    /// before the segmenter's 5-consecutive start rule — so v1.0 segmentation
    /// behavior is preserved (`AC-052` onset recall, harness Gate 3).
    #[test]
    fn stage1_energy_failsafe_wakes_on_loud_tone_preserving_segments() {
        let bus = EventBus::default();
        let mut pipe = test_pipeline(&bus);
        let mut speech: Vec<f32> = (0..16_000 * 12 / 10)
            .map(|i| 0.25 * (2.0 * PI * 190.0 * (i as f32 / 16_000.0)).sin())
            .collect();
        speech.extend(vec![0.0f32; 16_000]);
        let mut all = Vec::new();
        for (i, f) in speech.chunks(512).enumerate() {
            all.extend(pipe.push_samples(f, 2_000 + i as i64 * VAD_FRAME_MS).unwrap());
        }
        let t = pipe.stage1_telemetry();
        assert_eq!(t.wakeups, 1);
        assert_eq!(t.wakeups_energy, 1);
        assert_eq!(t.wakeups_earshot, 0, "pure tones are not voice-like");
        assert_eq!(all.len(), 1);
        assert!(all[0].pcm_16k.len() > 16_000);
    }

    /// The cascade ON and OFF must produce identical segments (start, end,
    /// pcm bytes) across a lead-in, an inter-utterance gap long enough to
    /// re-arm Stage 1, and a hangover tail — the backlog replay is lossless.
    #[test]
    fn stage1_cascade_on_off_produce_identical_segments() {
        let mut raw: Vec<f32> = Vec::new();
        raw.extend(lcg_noise(31, 16_000, 0.002)); // 1 s lead-in
        raw.extend(synth_voice(16_000, 1.0, 0.12)); // utterance 1
        raw.extend(lcg_noise(32, 16_000 * 4, 0.002)); // 4 s gap (sleep + re-wake)
        raw.extend(synth_voice(16_000, 1.0, 0.12)); // utterance 2
        raw.extend(lcg_noise(33, 16_000, 0.002)); // 1 s tail
        let run = |enabled: bool| -> Vec<SegTuple> {
            let bus = EventBus::default();
            let mut pipe = test_pipeline(&bus);
            if !enabled {
                pipe.set_stage1_enabled(false);
            }
            let mut segs = Vec::new();
            for (i, f) in raw.chunks(512).enumerate() {
                segs.extend(pipe.push_samples(f, 1_000 + i as i64 * VAD_FRAME_MS).unwrap());
            }
            if let Some(s) = pipe.flush(999_999).unwrap() {
                segs.push(s);
            }
            segs.iter().map(seg_tuple).collect()
        };
        let a = run(false);
        let b = run(true);
        assert_eq!(a.len(), 2, "two utterances expected");
        assert_eq!(a, b, "cascade must not alter segmentation");
    }

    /// Full-stack A/B (Stage-0 resampler + Stage-1 pipeline driven exactly
    /// like the eval replay driver: 1024-sample native chunks, 512-sample
    /// pushes, scenario-end flush): identical 16 kHz stream bytes and
    /// identical segments with both cascade stages enabled. The post-speech
    /// tail uses above-gate (>-42 dBFS) but sub-VAD (<0.012 RMS) noise so the
    /// hangover completes live in both arms; the sub-gate lead-in exercises
    /// the ring + retroactive flush.
    #[test]
    fn cascade_full_stack_ab_identical_stream_and_segments() {
        let rate = 48_000u32;
        let mut raw: Vec<f32> = Vec::new();
        raw.extend(lcg_noise(51, rate as usize * 2, 0.002)); // 2 s sub-gate lead-in
        raw.extend(synth_voice(rate, 0.8, 0.12)); // speech
        raw.extend(lcg_noise(52, rate as usize, 0.035)); // 1 s above-gate sub-VAD tail
        raw.extend(lcg_noise(53, 700, 0.035)); // short end-of-unit chunk

        let run = |s0: bool, s1: bool| -> (Vec<f32>, Vec<SegTuple>) {
            let mut r = StreamingResampler::new(rate).unwrap();
            r.set_stage0_enabled(s0);
            let bus = EventBus::default();
            let mut pipe = test_pipeline(&bus);
            if !s1 {
                pipe.set_stage1_enabled(false);
            }
            let mut stream = Vec::new();
            let mut segs = Vec::new();
            let mut now = 60_000i64;
            let mut fed = 0usize;
            for c in raw.chunks(1024) {
                fed += c.len();
                let mut out = Vec::new();
                r.process_into(c, &mut out).unwrap();
                now = 60_000 + ((fed as i64) * 1_000) / rate as i64;
                for f in out.chunks(512) {
                    segs.extend(pipe.push_samples(f, now).unwrap());
                    stream.extend_from_slice(f);
                }
            }
            if let Some(s) = pipe.flush(now).unwrap() {
                segs.push(s);
            }
            (stream, segs.iter().map(seg_tuple).collect())
        };
        let (sa, ga) = run(false, false);
        let (sb, gb) = run(true, true);
        assert_eq!(sa, sb, "16 kHz stream must be byte-identical");
        assert_eq!(ga.len(), 1);
        assert_eq!(ga, gb, "segments must be identical");
    }

    /// After an utterance completes and ~2 s of quiet elapse, Stage 1 re-arms
    /// (asleep) and the next onset wakes it again (`REQ-AUD-07`).
    #[test]
    fn stage1_rearms_after_quiet_and_wakes_again() {
        let bus = EventBus::default();
        let mut pipe = test_pipeline(&bus);
        // Quiet lead-in first: the EnergySpectralVad initializes its adaptive
        // noise floor from the first frame, so a cold-start loud stream would
        // stay sub-threshold in v1.0 as well.
        let lead = lcg_noise(60, 512 * 16, 0.002); // 0.512 s
        let speech = &synth_voice(16_000, 1.0, 0.12)[..512 * 31]; // 0.992 s
        let quiet3 = lcg_noise(61, 512 * 94, 0.002); // 3.008 s
        let quiet2 = lcg_noise(62, 512 * 94, 0.002); // 3.008 s
        let feed = |pipe: &mut SpeechSegmentPipeline,
                        samples: &[f32],
                        t0: i64,
                        segs: &mut Vec<CompletedSegment>| {
            for (i, f) in samples.chunks(512).enumerate() {
                segs.extend(pipe.push_samples(f, t0 + i as i64 * VAD_FRAME_MS).unwrap());
            }
        };
        let mut segs = Vec::new();
        feed(&mut pipe, &lead, 1_000, &mut segs);
        feed(&mut pipe, speech, 1_512, &mut segs);
        assert!(pipe.is_speech_active(), "segment open through voiced speech");
        assert!(pipe.is_stage1_awake(), "awake through hangover");
        feed(&mut pipe, &quiet3, 2_504, &mut segs);
        assert_eq!(segs.len(), 1, "hangover finalized the segment");
        assert!(!pipe.is_stage1_awake(), "re-armed after sustained quiet");
        assert_eq!(pipe.stage1_telemetry().sleep_transitions, 1);
        feed(&mut pipe, speech, 5_512, &mut segs);
        assert_eq!(pipe.stage1_telemetry().wakeups, 2);
        feed(&mut pipe, &quiet2, 8_520, &mut segs);
        assert_eq!(segs.len(), 2);
    }

    /// The `AudioWakeNotify` edge wakeup fires exactly on speech onset and
    /// never during steady silence (`REQ-AUD-07`, `AC-053`).
    #[tokio::test]
    async fn stage1_wake_notify_fires_edge_wakeup_req_aud07() {
        let bus = EventBus::default();
        let mut pipe = test_pipeline(&bus);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let notify = pipe.wake_notify();
        let handle = tokio::spawn(async move {
            notify.notified().await;
            tx.send(()).unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // 2 s of room silence must not fire the edge wakeup.
        let quiet = lcg_noise(71, 16_000 * 2, 0.002);
        for (i, f) in quiet.chunks(512).enumerate() {
            pipe.push_samples(f, 1_000 + i as i64 * VAD_FRAME_MS).unwrap();
        }
        assert_eq!(pipe.stage1_telemetry().wakeups, 0);

        // Speech onset fires exactly one edge wakeup.
        let speech = synth_voice(16_000, 1.0, 0.12);
        for (i, f) in speech.chunks(512).enumerate() {
            pipe.push_samples(f, 65_000 + i as i64 * VAD_FRAME_MS).unwrap();
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), rx)
            .await
            .expect("edge wakeup fired on speech onset")
            .unwrap();
        handle.await.unwrap();
        assert_eq!(pipe.stage1_telemetry().wakeups, 1);
    }

    #[test]
    fn device_selector_handles_unplug_and_replug_ac001() {
        let mut sel = DeviceSelector::new(
            Some("usb-studio-mic".to_string()),
            vec!["macbook-mic".to_string()],
        );
        let both = vec![
            AudioDeviceDescriptor {
                uid: "macbook-mic".to_string(),
                display_name: "MacBook Pro Microphone".to_string(),
                is_default: true,
            },
            AudioDeviceDescriptor {
                uid: "usb-studio-mic".to_string(),
                display_name: "Studio USB".to_string(),
                is_default: false,
            },
        ];

        let (dev1, evt1) = sel.reconcile(&both).unwrap();
        assert_eq!(dev1.uid, "usb-studio-mic");
        assert!(matches!(evt1, Some(AudioEvent::DeviceAttached { .. })));

        // Unplug USB mic -> falls back cleanly to MacBook Pro Mic (`AC-001`).
        let unplugged = vec![both[0].clone()];
        let (dev2, evt2) = sel.reconcile(&unplugged).unwrap();
        assert_eq!(dev2.uid, "macbook-mic");
        assert!(matches!(evt2, Some(AudioEvent::DeviceFallback { .. })));

        // Reconnect USB mic -> automatically re-attaches (`AC-001`).
        let (dev3, evt3) = sel.reconcile(&both).unwrap();
        assert_eq!(dev3.uid, "usb-studio-mic");
        assert!(matches!(evt3, Some(AudioEvent::DeviceAttached { .. })));
    }

    #[test]
    fn silence_writes_zero_disk_and_speech_preserves_preroll_and_scrubs_ac002_ac003_ac033() {
        let dir = tempdir().unwrap();
        let store = MimirStore::open_in_memory().unwrap();
        let bus = EventBus::default();
        let cfg = AudioConfig::default();

        let mut pipe = SpeechSegmentPipeline::new(
            cfg,
            Some(dir.path().to_path_buf()),
            Box::new(EnergySpectralVad::default()),
            store.clone(),
            bus.clone(),
        );

        // 4 seconds of pure silence -> 0 segments, 0 disk files, 0 UI telemetry while hidden (`AC-002`, `AC-026`).
        let mut rx = bus.subscribe();
        let silence = vec![0.0002f32; 16_000 * 4];
        let done_silence = pipe.push_samples(&silence, 1_000).unwrap();
        assert!(done_silence.is_empty());
        assert!(rx.try_recv().is_err()); // No telemetry published while UI is hidden!

        // Synthesize 1.2s voiced-like 180 Hz waveform followed by 800 ms hangover silence.
        let mut speech: Vec<f32> = (0..(16_000 * 12 / 10))
            .map(|i| {
                let t = i as f32 / 16_000.0;
                0.25 * (2.0 * std::f32::consts::PI * 180.0 * t).sin()
            })
            .collect();
        speech.extend(vec![0.0f32; 16_000]);

        let segs = pipe.push_samples(&speech, 5_000).unwrap();
        assert_eq!(segs.len(), 1);
        let seg = &segs[0];
        // Pre-roll (3s = 48k samples) + 1.2s speech + 0.65s hangover > 65k samples (`AC-003`).
        assert!(seg.pcm_16k.len() >= 48_000 + 18_000);
        let ogg_path = seg.audio_path.as_ref().expect("ogg written");
        assert!(ogg_path.exists());
        assert!(ogg_path.metadata().unwrap().len() > 64);

        // Trigger secret scrub -> immediately unlinks `.ogg` from disk (`AC-033`)!
        let unlinked = pipe.scrub_utterance_audio(&seg.utterance_id).unwrap();
        assert_eq!(unlinked.as_ref(), Some(ogg_path));
        assert!(!ogg_path.exists());
        assert!(store.get_audio_segment(&seg.utterance_id).unwrap().unwrap().scrubbed);
    }

    #[test]
    fn runtime_audio_tuning_adjusts_floor_and_hangover_live() {
        let store = MimirStore::open_in_memory().unwrap();
        let bus = EventBus::default();
        let mut pipe = SpeechSegmentPipeline::new(
            AudioConfig::default(),
            None,
            Box::new(EnergySpectralVad::default()),
            store,
            bus,
        );

        // Prime noise floor with quiet room tone (0.0015 RMS).
        let quiet = vec![0.0015f32; 16_000];
        assert!(pipe.push_samples(&quiet, 0).unwrap().is_empty());

        // Soft voice right above room floor (~0.0085 RMS = -41.4 dBFS): below default
        // 0.012 floor gate, so default settings do not open an utterance.
        let soft_voice = |ms: usize| -> Vec<f32> {
            (0..16_000 * ms / 1_000)
                .map(|i| {
                    let t = i as f32 / 16_000.0;
                    0.012 * (2.0 * std::f32::consts::PI * 220.0 * t).sin()
                })
                .collect()
        };
        assert!(pipe.push_samples(&soft_voice(600), 1_000).unwrap().is_empty());
        assert!(!pipe.is_speech_active());

        // Apply Soft/Desk runtime tuning live (floor 0.006 RMS, hangover 1100 ms):
        // soft speech now triggers AND stays unbroken across an 800 ms inter-word pause!
        pipe.apply_runtime_tuning(&RuntimeAudioTuning::preset_soft_desk());
        assert!(pipe.push_samples(&soft_voice(500), 2_000).unwrap().is_empty());
        assert!(pipe.is_speech_active(), "soft speech should open under Soft/Desk tuning");

        // 800 ms pause (< 1100 ms hangover) must NOT prematurely endpoint the utterance.
        let pause_800ms = vec![0.0015f32; 16_000 * 800 / 1_000];
        let mid_segs = pipe.push_samples(&pause_800ms, 2_500).unwrap();
        assert!(mid_segs.is_empty(), "800 ms pause should not chop utterance");
        assert!(pipe.is_speech_active());

        // Continue speaking, then 1400 ms silence finalizes as one single intact segment.
        assert!(pipe.push_samples(&soft_voice(500), 3_300).unwrap().is_empty());
        let end_silence = vec![0.0015f32; 16_000 * 1_400 / 1_000];
        let done = pipe.push_samples(&end_silence, 3_800).unwrap();
        assert_eq!(done.len(), 1);
    }
}
