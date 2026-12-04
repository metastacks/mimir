//! `mimir-audio`: Energy-efficient microphone capture (`cpal`), pinned-device
//! fallback, lock-free SPSC ring buffer (`ringbuf`), resampling (`rubato`),
//! two-stage VAD with 3s pre-roll (`SileroHybridVad` with optional verified
//! Silero VAD v5 INT8 ONNX model + `EnergySpectralVad` fallback), VAD-gated
//! Opus/Ogg disk archiving, and immediate secret-triggered `.ogg` scrubbing
//! (`SPEC-01`, `SPEC-11`).

use anyhow::{Context, Result};
use chrono::{TimeZone, Utc};
use mimir_core::config::AudioConfig;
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

pub mod silero;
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
}

/// Ultra-low-power two-stage acoustic VAD (Stage 0 absolute + adaptive room noise floor
/// gate + Stage 1 voiced-band SNR & zero-crossing contour) running in nanoseconds with
/// zero heap allocations. Prevents room hum / HVAC from waking the STT GPU (`SPEC-01`).
pub struct EnergySpectralVad {
    noise_floor_rms: f32,
    initialized: bool,
}

impl Default for EnergySpectralVad {
    fn default() -> Self {
        Self {
            noise_floor_rms: 0.006,
            initialized: false,
        }
    }
}

impl VadDetector for EnergySpectralVad {
    fn speech_probability(&mut self, frame: &[f32]) -> f32 {
        if frame.is_empty() {
            return 0.0;
        }
        let sum_sq: f32 = frame.iter().map(|s| s * s).sum();
        let rms = (sum_sq / frame.len() as f32).sqrt();

        if !self.initialized {
            self.noise_floor_rms = rms.clamp(0.003, 0.025);
            self.initialized = true;
        }

        // Stage 0: Absolute floor gate (~ -38 dBFS). Quiet room hum never wakes STT/GPU.
        if rms < 0.012 {
            // Fast downward adaptation, gentle upward adaptation to track room noise cleanly.
            let alpha = if rms < self.noise_floor_rms { 0.05 } else { 0.01 };
            self.noise_floor_rms = ((1.0 - alpha) * self.noise_floor_rms + alpha * rms).max(0.003);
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

        let snr = (rms / self.noise_floor_rms.max(0.003)).min(40.0);
        if snr < 3.0 {
            self.noise_floor_rms = (0.985 * self.noise_floor_rms + 0.015 * rms).min(0.03);
            return 0.05;
        }
        let raw_prob = ((snr - 2.8) / 5.5).clamp(0.0, 1.0) * zcr_weight;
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
        }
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
            let mut frame = [0.0f32; VAD_FRAME_SAMPLES];
            for slot in &mut frame {
                *slot = self.staging.pop_front().unwrap_or(0.0);
            }

            let prob = self.vad.speech_probability(&frame);
            let rms = frame_rms_db(&frame);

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
                for &s in &frame {
                    if self.pre_roll.len() >= self.pre_roll_capacity {
                        self.pre_roll.pop_front();
                    }
                    self.pre_roll.push_back(s);
                }

                if prob >= self.cfg.speech_start_threshold {
                    self.consecutive_voiced_frames += 1;
                    // Require 5 consecutive voiced frames (160 ms) to reject brief desk taps / clicks.
                    if self.consecutive_voiced_frames >= 5 {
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
                state.pcm_accum.extend_from_slice(&frame);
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

            now_ms += VAD_FRAME_MS;
        }

        Ok(completed)
    }

    pub fn flush(&mut self, now_ms: i64) -> Result<Option<CompletedSegment>> {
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
pub struct StreamingResampler {
    source_rate: u32,
    decim_rem: Vec<f32>,
    fft: Option<FftFixedIn<f32>>,
    fft_rem: Vec<f32>,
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
        Ok(Self {
            source_rate,
            decim_rem: Vec::with_capacity(64),
            fft,
            fft_rem: Vec::with_capacity(2048),
        })
    }

    pub fn source_rate(&self) -> u32 {
        self.source_rate
    }

    /// Resamples `input` into `out` (cleared first, reusing caller's buffer capacity).
    pub fn process_into(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<()> {
        out.clear();
        if input.is_empty() {
            return Ok(());
        }
        if self.source_rate == TARGET_SAMPLE_RATE {
            out.extend_from_slice(input);
            return Ok(());
        }
        if self.source_rate > TARGET_SAMPLE_RATE && self.source_rate.is_multiple_of(TARGET_SAMPLE_RATE) {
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
pub fn resample_mono_to_16k(input: &[f32], source_rate: u32) -> Result<Vec<f32>> {
    if source_rate == TARGET_SAMPLE_RATE || input.is_empty() {
        return Ok(input.to_vec());
    }
    let mut r = StreamingResampler::new(source_rate)?;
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
    use tempfile::tempdir;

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
}
