---
id: SPEC-01
title: Audio Capture, VAD & Disk Recording
status: verified
phase: mvp
depends_on:
  - SPEC-00
crates:
  - mimir-audio
acceptance_criteria:
  - AC-001
  - AC-002
  - AC-003
  - AC-004
---

# SPEC-01: Audio Capture, VAD & Disk Recording

## 1. Purpose

Provide rock-solid, always-on capture from a **user-designated microphone** with minimal Apple Silicon battery impact, automatic device recovery (e.g., docking/undocking AirPods, USB studio mic, or MacBook Pro internal mic), accurate Voice Activity Detection (VAD), and compact local disk recording for auditability, replay, and delayed re-transcription.

---

## 2. Requirements

- `REQ-AUD-01`: Users MUST be able to pin a specific input device (by stable device UID + display name) and define an ordered fallback policy (e.g., `Pinned USB Mic -> MacBook Pro Microphone`, never accidentally switching to a Bluetooth headset HFP profile unless explicitly selected).
- `REQ-AUD-02`: Continuous background listening during silence MUST consume **< 2.0% average CPU** on an Apple Silicon MacBook Pro (target: running on Efficiency cores via OS-scheduled CoreAudio callbacks with zero busy-wait polling).
- `REQ-AUD-03`: The real-time audio callback thread MUST perform **zero heap allocations, zero locks, and zero disk/network I/O** — writing PCM frames solely into a lock-free SPSC ring buffer (`ringbuf`).
- `REQ-AUD-04`: Speech audio MUST be recorded to disk in a space-efficient, crash-safe, timestamped format with configurable retention and an instant Privacy Pause toggle that stops capture at the OS stream level (extinguishing macOS's orange microphone indicator when paused).
- `REQ-AUD-05`: The audio pipeline MUST emit throttled RMS energy / VAD telemetry events only when a UI subscriber is active, avoiding unnecessary wake-ups when the popover is closed. Runtime acoustic tuning (`RuntimeAudioTuning` via `UiCommand::UpdateAudioTuning`) applies live to `EnergySpectralVad`, `SpeechSegmentPipeline`, and `WhisperLocalSttEngine` (noise-gate floor, SNR margin, onset/continuation hysteresis, onset debounce frames, hangover endpointing timeout, AGC max gain, and live partial stride) with optional persistence to `config.toml`.
- `REQ-AUD-06` *(v1.1 — 4-Stage Low-Power Cascade)*: `mimir-audio` MUST execute a **Stage-0 pre-resampler integer/SIMD noise floor gate** (`< -42 dBFS`, `< 200 ns`/buffer, zero heap allocations) over raw-rate capture frames **before** `StreamingResampler`, continuously overwriting a 3-second raw-rate circular pre-roll ring so `rubato` resampling is skipped completely during room silence and retroactively applied to the 3-second pre-roll upon voice onset (`>= 98%` initial-syllable preservation).
- `REQ-AUD-07` *(v1.1 — Stage-1 Micro-VAD & Edge Wakeup)*: Frames passing Stage 0 MUST pass through a pure-Rust L1-cache **Stage-1 `earshot` micro-VAD** (`no_std`, `~8 KiB` state, `256`-sample `16 ms` frames) that rejects typing, clicks, HVAC hum, and desk thumps before firing an `AudioWakeNotify` (`Arc<tokio::sync::Notify>`) edge wakeup only when voice-like energy sustains `>= 120 ms`—eliminating periodic `64 ms` idle worker polling loops (`0` idle async wakeups/min) and exposing per-stage `AudioCascadeTelemetry` counters for `mimir-eval` (`SPEC-12`).

---

## 3. Capture & Processing Pipeline

```mermaid
flowchart LR
    DEV["Pinned Mic<br/>(cpal: CoreAudio / PipeWire / AAudio)"]
    CB["RT Audio Callback<br/>(zero-alloc, lock-free)"]
    RB["Lock-Free RingBuf<br/>(ringbuf, 2s capacity)"]
    RS["Downmix + Resampler<br/>(mono 16 kHz f32 via rubato,<br/>bypassed if HW is 16 kHz)"]
    PRE["Pre-Roll Ring<br/>(3.0s circular buffer)"]
    VAD["Silero VAD v5 INT8<br/>(512 samples / 32 ms frames)"]
    SEG["Speech Segmenter<br/>(hangover 600 ms, max 30s split)"]
    DISK["Opus/Ogg Segment Writer<br/>(16–24 kbps mono, fsync on close)"]
    STT["AudioFrame / SpeechChunk<br/>to mimir-stt"]
    TEL["Throttled Telemetry<br/>(RMS + VAD prob, 15 Hz if UI open)"]

    DEV --> CB --> RB --> RS
    RS --> PRE
    RS --> VAD
    VAD --> SEG
    PRE --> SEG
    SEG --> DISK
    SEG --> STT
    VAD -.-> TEL
```

---

## 4. Technical Design & Crate Choices

### 4.1 Audio Input & Device Management (`cpal`)
- **Library**: `cpal` (CoreAudio on macOS, PipeWire/ALSA on Linux, AAudio on Android).
- **Format Negotiation & Zero-Alloc Resampling**:
  - Request mono `16,000 Hz` directly when the device supports it; otherwise capture at native device sample rate (commonly `48,000 Hz` on macOS CoreAudio) and resample on the dedicated worker thread via a persistent `StreamingResampler`:
    - Exact integer ratios (`48 kHz -> 16 kHz`, `32 kHz -> 16 kHz`) use a zero-allocation boxcar decimation pass (0 FFTs, 0 heap allocations per tick).
    - Non-integer rates (`44.1 kHz`) reuse a single `rubato::FftFixedIn` instance across ticks.
  - **Stage-0 Pre-Resample Silence Shortcut & Adaptive Cadence**: When no speech is active and the Popover HUD is closed, chunks below `-48 dBFS` (`RMS < 0.004`) bypass resampling and VAD framing completely, and the worker sleeps `64 ms` (`15.6 Hz`) instead of `32 ms` (`31.25 Hz`).
  - **Throttled Deadband Telemetry**: When the Popover HUD is open, `AudioEvent::Telemetry` is capped at `<= 10 Hz` (`100 ms`) and suppresses redundant idle silence frames (`< -48 dBFS`) so WebKit's Metal compositor stays quiescent during quiet periods.
  - Explicitly avoid triggering Bluetooth HFP/SCO downgrade on AirPods unless the user intentionally pinned AirPods as the Mimir microphone!
- **Hot-Plug & Sleep/Wake Recovery**:
  - Listen for OS audio device list changes and macOS sleep/wake notifications (`mimir-platform`).
  - If the pinned device disappears: emit `AudioEvent::DeviceUnavailable`, fall back according to `fallback_policy` (either pause cleanly or switch to fallback mic with a menu bar indicator), and automatically re-attach within 2 seconds when the pinned device returns.

### 4.2 Voice Activity Detection (`SileroHybridVad`)
- **Model**: Silero VAD v5 quantized **INT8 ONNX** (`mimir-audio` crate, `SileroHybridVad` + `SileroVadConfig`). The pinned reference artifact is the k2-fsa 16 kHz export `silero_vad_v5.onnx` (SHA-256 `6b99cbfd…74396`, 2,313,101 bytes) served from the sherpa-onnx GitHub release mirror; INT8 dynamic-quantized exports of the same v5 graph are pin-compatible via `SileroVadConfig::expected_sha256`. The core executes as a pure-Rust stateful recurrent scorer today, with the `ort` session executing the same pinned graph as a drop-in future upgrade (the 512-sample stateful frame contract is already identical).
- **One-Shot Model Verification (`new()`, never in the hot path)**: when `SileroVadConfig::model_path` is set, the file is verified exactly once at construction — streaming SHA-256 (constant memory) plus ONNX container sanity checks (protobuf header shape, `ir_version`, producer string, size bounds 16 KiB..=64 MiB). The outcome is reported via `SileroModelStatus` (`NotConfigured` / `ModelMissing` / `InvalidModel` / `HashMismatch` / `Active`).
- **Clean Fallback**: a missing, corrupt, or digest-mismatched model file **never fails the pipeline** — the detector degrades to the pure-Rust `EnergySpectralVad` (zero-crossing-rate + band-energy scoring) and logs a warning. A session with no configured model behaves identically to today's baseline.
- **Two-Stage Energy Gate (Battery Optimization)**:
  1. **Stage 0 — Fast RMS Floor Gate**: Compute frame RMS energy in pure Rust (~nanoseconds). Frames below `-38 dBFS` (`RMS < 0.012`, `SileroVadConfig::stage0_rms_gate`) return the reject probability (`0.02`) immediately without waking the Silero core, downstream STT, or the GPU. Sustained Stage-0 silence (`32` consecutive gated frames ≈ 1.0 s, `silence_reset_frames`) zeroes the recurrent state so the next utterance starts from a clean initial condition.
  2. **Stage 1 — Stateful Silero Core / Voiced Gate**: Runs on exact **512-sample frames** (`32 ms` @ 16 kHz — the Silero v5 chunk contract), buffering partial inputs between calls and carrying recurrent state across frames (64-cell layer-1 band-envelope hidden state over Hann-windowed Goertzel bands spanning 80–3800 Hz, layer-2 gated context cell, sigmoid speech-probability readout). The core mirrors the stateful LSTM-decoder contract of the v5 graph (which feeds a `[2, 1, 128]` state tensor between 512-sample chunks), with zero-crossing-rate speech-band filtering (`0.012..0.28`), pre-emphasis, and spectral-spread gating to reject broadband noise and pure tones.
- **Endpointing Parameters (Configurable)**:
  - `speech_start_threshold`: `0.55` (consecutive active frames required: `5` = `160 ms` to reject transient desk taps, coughs, and room HVAC hum)
  - `speech_end_threshold`: `0.35`
  - `pre_roll_ms`: `3000` (so the first syllable or wake word `"Mimir..."` is never clipped!)
  - `hangover_silence_ms`: `650` (natural pause tolerance before finalizing an utterance)
  - `max_utterance_ms`: `30_000` (force-flush long monologues so the sliding window stays live)

### 4.3 Disk Archiving & Retention (`ADR-003`)
- **Recommended Default Mode**: `vad_gated_opus`
  - Encodes every detected speech segment (including pre-roll + hangover) to **Opus in an Ogg container** (`16 kHz` mono, `20 kbps` VBR).
  - Storage footprint: **~9 MB per hour of active speaking**, **0 bytes during silence** (~30–60 MB for a full meeting-heavy workday).
  - Optional Mode: `continuous_opus` for users who want unbroken wall-clock audio history (~9 MB/hr continuous).
  - Optional Mode: `ephemeral` (in-memory only; zero audio persisted to disk, transcripts only).
- **On-Disk Layout**:
  ```text
  ~/Library/Application Support/Mimir/   # XDG on Linux; app-private dir on Android
  ├── mimir.db                           # SQLite (WAL + FTS5) metadata, transcripts, events
  ├── config.toml                        # User config (non-secret)
  └── audio/
      └── YYYY-MM-DD/
          └── seg_<unix_ms>_<ulid>.ogg   # Atomic write (.tmp -> rename) + SQLite index row
  ```
- **Retention, Pruning & Spoken-Secret Scrubbing**:
  - **Immediate Secret Scrub (`SPEC-11`)**: Whenever `mimir-guard` flags a spoken password, PIN, OTP, card, or SSN in an utterance (`GuardEvent::ScrubUtteranceAudio`), `mimir-audio` immediately unlinks/deletes the corresponding `.ogg` segment from disk (default `scrub_audio_on_secret = true`) so raw audio of spoken credentials is never retained.
  - Background retention sweeper runs once per hour: deletes `.ogg` segments older than `audio_retention_days` (default: `14`), while optionally keeping guarded text transcripts longer (`transcript_retention_days`, default: `90` or unlimited).
  - Supports macOS FileVault (standard disk encryption) and optional future per-file AEAD encryption.

---

## 5. Trait & Event Contracts (`mimir-core`)

```rust
// Conceptual interface contracts (specification only; not implementation)

pub enum RecordingMode {
    VadGatedOpus,
    ContinuousOpus,
    Ephemeral,
}

pub enum AudioEvent {
    DeviceAttached { device_uid: String, display_name: String, sample_rate: u32 },
    DeviceFallback { missing_uid: String, active_uid: String },
    DeviceUnavailable { missing_uid: String },
    CapturePaused { reason: PauseReason },
    SpeechStarted { utterance_id: UtteranceId, started_at_ms: i64 },
    AudioFrameChunk { utterance_id: UtteranceId, seq: u32, pcm_16k: Arc<[f32]>, timestamp_ms: i64 },
    SpeechEnded {
        utterance_id: UtteranceId,
        started_at_ms: i64,
        ended_at_ms: i64,
        audio_path: Option<PathBuf>,
        duration_ms: u32,
    },
    Telemetry { rms_db: f32, vad_probability: f32, is_speech: bool },
}
```

---

## 6. Apple Silicon Power & Thermal Budget

| Operating State | Target CPU (M-series) | Target RAM (Core) | Disk Write Rate |
|---|---|---|---|
| Paused (Privacy Off) | `0.0%` (OS stream dropped) | `< 35 MB` | `0 B/s` |
| Idle Listening (Silence, Popover Closed) | `< 1.5%` MVP (`< 0.2%` E-core in `v1.1`) | `< 60 MB` MVP (`< 20 MB` `mimird` in `v1.1`) | `0 B/s` (VAD-gated) |
| Active Speech (VAD + Opus + Local STT) | `< 12%` burst (ANE/Metal offloaded) | `< 350 MB` (model loaded) | `~2.5 KB/s` |

> **Post-MVP `v1.1` Power-Gated Cascade (`SPEC-08` §5)**: Evolves idle listening into a 4-stage interrupt-driven funnel — Stage 0 pre-resampler noise floor (`< 200 ns`, skipping `rubato` on silence) → Stage 1 [`earshot`](https://crates.io/crates/earshot) pure-Rust L1-cache micro-VAD (`< 1 µs`, `~8 KiB`) → Stage 2 Apple ANE `SpeechDetector` / `SoundAnalysis` (or `Silero VAD v5` + `sherpa-onnx` KWS) spoken-language gate → Stage 3 on-demand full STT — eliminating the `64 ms` worker polling loop during silence.

---

## 7. Platform Portability Notes

- **macOS (MVP)**: CoreAudio via `cpal`; `NSWorkspace` sleep/wake hooks; explicit mic permission check (`AVCaptureDevice.authorizationStatus`).
- **Linux (Post-MVP)**: PipeWire / ALSA via `cpal`; D-Bus `logind` suspend/resume hooks.
- **Android (Post-MVP)**: AAudio via `cpal` wrapped inside an Android `ForegroundService` (`microphone` foreground service type) with explicit AudioFocus handling.

---

## 8. Non-Goals (MVP)

- Loopback / system audio capture (other participants' voices from Zoom/Meet) — deferred to Post-MVP because Granola already captures meeting audio.
- Multi-microphone beamforming or simultaneous multi-device recording.
