---
id: SPEC-02
title: Streaming STT & TTS Pipeline
status: verified
phase: mvp
depends_on:
  - SPEC-00
  - SPEC-01
crates:
  - mimir-stt
acceptance_criteria:
  - AC-005
  - AC-006
  - AC-007
---

# SPEC-02: Streaming STT & TTS Pipeline

## 1. Purpose

Convert live speech segments from `mimir-audio` into **low-latency partial captions** (so the top-right popover HUD feels alive while you speak) and **high-accuracy finalized transcripts** (for the sliding-window brain, search index, and action triggers), building directly on battle-tested open-source Rust STT ecosystems while keeping Speech-to-Text and future Text-to-Speech (TTS) cleanly swappable behind traits.

---

## 2. Requirements

- `REQ-STT-01`: The default MVP STT pipeline MUST run **100% locally on Apple Silicon** with zero mandatory cloud STT cost and full offline capability.
- `REQ-STT-02`: Streaming partial transcripts MUST appear in the UI within **≤ 500 ms** of spoken words during active speech, and finalized utterance transcripts MUST complete within **≤ 1.2 s** of end-of-speech for typical 2–15 s utterances.
- `REQ-STT-03`: The STT subsystem MUST abstract engines behind a `SttEngine` trait so local models (`Parakeet TDT`, `Moonshine`, `Whisper`) and optional cloud streaming providers (`Deepgram`, `Gemini Live`) can be swapped via configuration without altering downstream crates.
- `REQ-STT-04`: Model downloads and integrity verification (SHA-256) MUST be managed cleanly on first run into Mimir's local model cache directory (`~/Library/Application Support/Mimir/models/ggml-base.en.bin` via automatic background bootstrap + hot-swap or `mimir --download-model`), with clear progress reported to the UI.
- `REQ-TTS-01`: Define a forward-compatible `TtsEngine` trait (stubbed/optional in MVP, active Post-MVP) so Mimir can later speak concise responses into your headphones when explicitly enabled (never playing audio aloud during an unmuted meeting).
- `REQ-STT-05` *(v1.1 — Stage-2 Spoken-Language Gate & `LocalAgreement-2` Prefix Stabilization)*: `mimir-stt` MUST (a) gate Stage-3 full transcription behind a pluggable `SpokenLanguageGate` trait—using a macOS Apple Neural Engine (ANE) adapter (`SoundAnalysis` / `SpeechDetector`, `0%` GPU) on `target_os = "macos"` with a portable pure-Rust harmonicity + `3–8 Hz` syllable-modulation / optional `sherpa-onnx` fallback rejecting coughs, laughter, desk bumps, and steady music (`<= 5%` ESC-50 noise leak into Stage 3), and (b) stabilize streaming `TranscriptEvent::Partial` emissions via a `LocalAgreement-2` policy splitting each hypothesis into `confirmed_prefix: GuardedText`, `volatile_tail: GuardedText`, and a monotonic `revision: u64`—strictly piping the full concatenated hypothesis through `SpeechGuard` (`SPEC-11`) *before* splitting so no spoken secret straddling the prefix/tail boundary can ever escape unredacted.

---

## 3. Recommended Architecture: Two-Stage Split Pipeline (`ADR-002`)

Modern Rust local meeting/dictation tools (such as *Handy* via `transcribe-rs`, *Screenpipe/audiopipe*, *Hyprnote*, and `sherpa-onnx` pipelines) converge on a **two-stage pipeline** that delivers both instant visual responsiveness and high transcription accuracy without draining battery:

```mermaid
flowchart LR
    FRAMES["AudioFrameChunk<br/>(16 kHz f32 streaming)"] --> FAST["Stage A: Streaming Preview<br/>(sherpa-onnx Zipformer)"]
    FAST --> GUARD["Post-STT Guard (SPEC-11)<br/>(<100µs PIN/Password/Key Scrub)"]
    GUARD -->|"TranscriptEvent::Partial<br/>(GuardedText, <400ms)"| UI["Popover Live Transcript"]

    END["SpeechEnded<br/>(full utterance PCM)"] --> FINAL["Stage B: Final High-Accuracy Pass<br/>(transcribe-rs: Parakeet TDT v3 CoreML<br/>OR Whisper Metal/CoreML)"]
    FINAL --> GUARD
    GUARD -->|"TranscriptEvent::Final<br/>(GuardedText)"| BUS["Event Bus -> Brain + SQLite + UI"]
```

### Engine Comparison & Selection Matrix

| Engine / Crate | Execution Backend (Apple Silicon) | Footprint | Strengths | Role in Mimir |
|---|---|---|---|---|
| **`transcribe-rs` + NVIDIA Parakeet TDT v3 (INT8 ONNX)** *(Recommended Primary Finalizer)* | `ort` with CoreML EP (ANE + Accelerate) / CPU fallback on Linux & Android | ~650 MB disk, ~400 MB RAM | Exceptional English accuracy, native punctuation/capitalization, blazingly fast (10–30× faster than real-time on Apple Silicon), lower hallucination rate on short silence than Whisper. | **Primary Final STT Engine** |
| **`transcribe-rs` + `whisper.cpp` (`large-v3-turbo` / `small.en`)** | Metal GPU + CoreML Encoder (ANE) | ~450 MB – 1.5 GB | Battle-tested multilingual accuracy; massive community & pre-compiled CoreML encoders. | **Supported Alternative / Multilingual Fallback** |
| **`sherpa-onnx` / `sherpa-rs` (Streaming Zipformer)** | ONNX Runtime INT8 (CPU E-cores / CoreML) | ~80–150 MB | True frame-by-frame streaming partials (< 300 ms latency) + built-in lightweight keyword spotting (`"Mimir"`). | **Stage A Streaming Preview & Optional Local Wake-Word** |
| **Moonshine (`transcribe-rs` ONNX)** | `ort` CoreML / CPU | ~100–250 MB | Designed specifically for short variable-length voice commands without 30 s zero-padding overhead. | **Ideal Mobile / Android & Ultra-Light Laptop Profile** |
| **Cloud Streaming Adapter (Deepgram / Gemini Live)** | WebSocket / gRPC | 0 MB local | Lowest latency + optional cloud speaker diarization. | **Optional Opt-In Provider** |

### Memory & Idle Model Unloading (Energy Optimization)
- **Lazy Metal Initialization (`0 MB` idle GPU VRAM)**: `WhisperLocalSttEngine::new_lazy` starts with the Metal model **unloaded** (`0 MB` GPU residency sets, `0%` GPU activity) and loads `ggml-base.en.bin` on demand in **~80 ms** on Apple Silicon when speech is confirmed.
- **Throttled Stage-2-Gated Streaming Partials & Gentle AGC**: Short utterances (`< 1.2 s` post-onset) run a single finalized pass on the trimmed audio (`0.006` RMS / `450 ms` lead-in) normalized by `apply_gentle_speech_agc` (lifts active `>= 0.005` RMS speech toward `-24 dBFS`, capped at `4×` and `0.85` peak). Longer utterances emit throttled (~`1.2 s` stride) live partials gated by `PortableSpokenLanguageGate` (including its `205–250 Hz` warm laptop-mic band) and `try_lock` so `finalize` is never blocked.
- **Automatic Idle Unload**: `SttEngine::unload_if_idle(now_ms, idle_timeout_ms)` automatically drops the loaded `WhisperEngine` and its Metal compute/KV buffers (~330 MB unified memory) after `unload_after_idle_mins` of silence (default: **2 minutes**, configurable in `config.toml`), returning Mimir to its `< 90 MB` idle footprint and `0%` GPU power.

### Local Model Artifact Registry & Bootstrap (`REQ-STT-04`)

`mimir-stt`'s `SttModelRegistry` materializes every local STT model artifact into Mimir's model cache directory (`~/Library/Application Support/Mimir/models/`; XDG equivalent on Linux/Android):

- **`ModelArtifactSpec`**: each artifact declares `id`, `engine_id`, `filename`, `download_url`, `expected_sha256`, `approx_bytes`, and its on-disk `ModelArtifactKind` (`SingleFile` or `TarGzBundle` with required member files). Built-in specs:
  - `ggml-base.en.bin` (147,964,211 bytes, SHA-256 `a03779c8…c002`) for both the `whisper-metal` and `whisper-cpu` engines, commit-pinned to `ggerganov/whisper.cpp@5359861c` on Hugging Face so the digest can never drift with the moving `main` ref. The two engine specs share one on-disk file (cache dedupes by filename).
  - `parakeet-tdt-0.6b-v3-int8` (~650 MB unpacked) for the `parakeet-coreml` engine: a `.tar.gz` bundle from `https://blob.handy.computer/parakeet-v3-int8.tar.gz` that extracts (archive root stripped) to the exact layout `transcribe-rs`'s `ParakeetModel::load` requires — `encoder-model.int8.onnx`, `decoder_joint-model.int8.onnx`, `nemo128.onnx`, `vocab.txt`. Upstream publishes no stable digest, so `expected_sha256` is `None` by default (operators mirroring the archive internally can pin one); integrity relies on the size guard, the required-member layout check, and on-load ONNX validation.
- **Cached lookup**: an artifact already on disk (single file, or a bundle directory with **every** required member present) resolves without any network access; a session memo skips re-hashing artifacts already verified in-process.
- **SHA-256 verification (streaming, constant memory)**: pinned digests are verified with a 64 KiB-chunk hasher — never loading a 150–650 MB model into RAM. A cached artifact whose digest no longer matches self-heals by re-downloading.
- **Atomic `.part` downloads**: downloads stream into `<name>.part` and are promoted by rename only after digest + size checks (±4× of `approx_bytes`, rejecting truncated/garbage responses) pass. Bundle archives are extracted into a `<name>.tmp` staging directory (rejecting path-escape entries) before the final atomic rename — a crashed bootstrap never leaves a half-written model behind, and no `.part`/`.tmp` residue survives a failed download.
- **Pluggable transport**: fetching goes through the `ModelFetcher` trait (production: streaming `reqwest` over rustls; tests: fixture-backed fetchers), so the full download → verify → extract → promote pipeline is verified without network access.
- **Concurrent bootstrap safety**: in-process downloads serialize on a registry lock with double-checked cache re-validation, so parallel first-run callers never interleave writes into the same `.part` file.

---

## 4. Handling Common Local-STT Pitfalls

1. **Whisper Silence Hallucinations**: Known Whisper failure mode (e.g., outputting `"Thank you for watching."` or `"[BLANK_AUDIO]"` on keyboard clicks).
   - Mitigations: Strict Silero VAD gating (`SPEC-01`), preferring Parakeet TDT as default, hallucination filter list + minimum speech duration (`>= 300 ms`) + no-speech probability threshold.
2. **Domain Vocabulary & Custom Terms**: Technical jargon, colleague names, product codenames (e.g., `"Granola"`, `"Obsidian"`, `"Mimir"`, `"Kubernetes"`, `"Panther Lake"`).
   - Mitigations: Inject hotwords / initial prompt bias dynamically from active Calendar meeting title, attendees list, and user glossary in `config.toml` where supported by the engine (Whisper initial prompt / sherpa hotwords / post-STT lightweight normalization in `mimir-brain`).
3. **Partial-to-Final Continuity**: The UI MUST smoothly replace provisional `Partial` text in-place using the shared `UtteranceId` when `Final` arrives, avoiding duplicate lines or scroll jumps.

---

## 5. Trait & Data Contracts (`mimir-core`)

```rust
// Conceptual interface contracts (specification only)

pub struct WordTiming {
    pub word: String,
    pub start_ms: u32,
    pub end_ms: u32,
    pub confidence: f32,
}

pub enum TranscriptEvent {
    Partial {
        utterance_id: UtteranceId,
        text: GuardedText, // Compile-time enforced post-STT redaction (SPEC-11)
        /// v1.1 (`REQ-STT-05`): Prefix agreed across consecutive LocalAgreement-2 windows
        /// (or native ANE finalized run). Empty if engine emits unstabilized partials.
        confirmed_prefix: GuardedText,
        /// v1.1 (`REQ-STT-05`): Mutable trailing hypothesis rendered softer until settled.
        volatile_tail: GuardedText,
        /// v1.1 (`REQ-STT-05`): Monotonic per-utterance revision counter for deterministic UI diffing.
        revision: u64,
        emitted_at_ms: i64,
    },
    Final {
        utterance_id: UtteranceId,
        text: GuardedText, // Compile-time enforced post-STT redaction (SPEC-11)
        quarantined_secret: bool,
        language: String,
        words: Vec<WordTiming>,
        started_at_ms: i64,
        ended_at_ms: i64,
        audio_path: Option<PathBuf>,
        engine_id: String,
        inference_ms: u32,
    },
    Discarded {
        utterance_id: UtteranceId,
        reason: DiscardReason, // TooShort, HallucinationFiltered, Empty, QuarantinedSecret
    },
}

#[async_trait]
pub trait SttEngine: Send + Sync {
    fn id(&self) -> &str;
    fn supports_streaming(&self) -> bool;
    async fn feed_frame(&self, utterance_id: UtteranceId, pcm_16k: &[f32]) -> Result<Option<String>>;
    async fn finalize(&self, utterance_id: UtteranceId, full_pcm_16k: &[f32], hint_vocab: &[String]) -> Result<TranscriptEvent>;
}

#[async_trait]
pub trait TtsEngine: Send + Sync {
    fn id(&self) -> &str;
    async fn synthesize_stream(&self, text: &str) -> Result<AudioOutputStream>;
}
```

---

## 6. Future TTS Path (Post-MVP Ready)

While MVP delivers Mimir responses visually in the top-right popover and pop-up prompt boxes (ideal during meetings), `mimir-stt` reserves the `TtsEngine` trait for Post-MVP voice-back (e.g., local Kokoro-ONNX / Piper or Gemini TTS), strictly gated by a safety invariant: **Mimir MUST NEVER emit spoken TTS audio while an unmuted meeting is active unless headphones-only routing is explicitly confirmed by the user.**

---

## 7. Non-Goals (MVP)

- Multi-speaker diarization on the single local mic stream (MVP captures only the user's designated microphone; speaker attribution for other meeting attendees comes from Granola context in `SPEC-03` & `SPEC-05`).
- Real-time translation across languages.
