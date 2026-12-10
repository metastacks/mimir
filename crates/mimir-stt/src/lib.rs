//! `mimir-stt`: Pluggable local-first Speech-to-Text (`SPEC-02`) and forward-compatible
//! headphone-gated TTS (`REQ-TTS-01`), strictly piped through `mimir-guard` (`SPEC-11`)
//! so raw unscreened STT strings NEVER leave this crate (`AC-005`–`AC-007`, `AC-031`–`AC-034`).
//!
//! [`SttModelRegistry`] (`REQ-STT-04`) materializes local model artifacts — cached lookup,
//! streaming SHA-256 verification, and atomic `.part` downloads with self-healing.

use anyhow::{bail, Result};
use async_trait::async_trait;
use mimir_core::{
    DiscardReason, EventBus, GuardEvent, MimirEvent, MimirStore, RawSttOutput,
    SituationalContext, SttEngine, TranscriptEvent, TtsEngine, UtteranceId, WordTiming,
    is_tts_allowed,
};
use mimir_guard::SpeechGuard;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

pub mod local_agreement;
pub mod registry;
pub mod spoken_language_gate;

pub use local_agreement::LocalAgreement2;
pub use registry::{
    ModelArtifactKind, ModelArtifactSpec, ModelFetcher, ReqwestModelFetcher, SttModelRegistry,
    PARAKEET_TDT_V3_INT8_APPROX_BYTES, PARAKEET_TDT_V3_INT8_DIR, PARAKEET_TDT_V3_INT8_REQUIRED_FILES,
    PARAKEET_TDT_V3_INT8_URL, WHISPER_GGML_BASE_EN_BYTES, WHISPER_GGML_BASE_EN_FILENAME,
    WHISPER_GGML_BASE_EN_SHA256, WHISPER_GGML_BASE_EN_URL,
};
pub use spoken_language_gate::{
    GateFeatures, SpokenLanguageDecision, SpokenLanguageGate, default_spoken_language_gate,
};

/// Known Whisper / ASR silence hallucinations filtered before reaching Brain or UI (`AC-006`).
const HALLUCINATION_PHRASES: &[&str] = &[
    "thank you for watching",
    "thanks for watching",
    "thank you for listening",
    "please subscribe",
    "subtitles by",
    "amara.org",
    "and the other one",
    "[blank_audio]",
    "(blank audio)",
    "[silence]",
    "[music]",
    "you",
];

pub fn is_hallucination(raw: &str, duration_ms: u32) -> bool {
    let normalized = raw
        .trim()
        .trim_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace())
        .to_ascii_lowercase();
    if normalized.is_empty() {
        return true;
    }
    if normalized == "you" && duration_ms < 700 {
        return true;
    }
    HALLUCINATION_PHRASES
        .iter()
        .filter(|&&p| p != "you")
        .any(|&phrase| normalized == phrase || normalized.starts_with(phrase))
}

/// Orchestrates streaming partials + final utterances, enforcing hallucination rejection
/// and mandatory `SpeechGuard` (`GuardedText`) sanitization at the egress boundary.
///
/// v1.1 (`REQ-STT-05`): a pluggable [`SpokenLanguageGate`] (Stage-2) screens
/// completed segments for spoken language *before* Stage-3 full transcription,
/// and streaming partials are stabilized through [`LocalAgreement2`]
/// (`confirmed_prefix` / `volatile_tail` / `revision`).
pub struct SttCoordinator {
    engine: RwLock<Arc<dyn SttEngine>>,
    guard: Arc<SpeechGuard>,
    store: MimirStore,
    bus: EventBus,
    hint_vocab: Vec<String>,
    language_gate: RwLock<Arc<dyn SpokenLanguageGate>>,
    la2: LocalAgreement2,
}

impl SttCoordinator {
    pub fn new(
        engine: Arc<dyn SttEngine>,
        guard: Arc<SpeechGuard>,
        store: MimirStore,
        bus: EventBus,
        hint_vocab: Vec<String>,
    ) -> Self {
        Self {
            engine: RwLock::new(engine),
            guard,
            store,
            bus,
            hint_vocab,
            language_gate: RwLock::new(default_spoken_language_gate()),
            la2: LocalAgreement2::new(),
        }
    }

    /// Hot-swaps the Stage-2 spoken-language gate (`REQ-STT-05` pluggable
    /// seam; defaults to the portable harmonicity/syllable analyzer, or the
    /// ANE adapter seam on macOS).
    pub fn set_language_gate(&self, gate: Arc<dyn SpokenLanguageGate>) {
        *self.language_gate.write().expect("stt lock poisoned") = gate;
    }

    /// Hot-swap STT engine (`parakeet-coreml`, `whisper-metal`, `replay`) at runtime (`AC-007`).
    pub fn swap_engine(&self, new_engine: Arc<dyn SttEngine>) {
        *self.engine.write().expect("stt lock poisoned") = new_engine;
    }

    /// Live-applies runtime AGC and streaming partial stride tuning to the active STT engine.
    pub fn apply_runtime_tuning(&self, tuning: &mimir_core::RuntimeAudioTuning) {
        let engine = self.engine.read().expect("stt lock poisoned").clone();
        engine.apply_runtime_tuning(tuning);
    }

    pub fn active_engine_id(&self) -> String {
        self.engine.read().expect("stt lock poisoned").id().to_string()
    }

    /// Unloads idle STT model weights / Metal GPU residency sets to minimize idle RAM & GPU usage.
    pub fn maybe_unload_idle(&self, now_ms: i64, idle_timeout_ms: i64) -> bool {
        let engine = self.engine.read().expect("stt lock poisoned").clone();
        engine.unload_if_idle(now_ms, idle_timeout_ms)
    }

    pub async fn on_audio_frame(
        &self,
        utterance_id: &UtteranceId,
        pcm_16k: &[f32],
        now_ms: i64,
    ) -> Result<Option<TranscriptEvent>> {
        let engine = self.engine.read().expect("stt lock poisoned").clone();
        if !engine.supports_streaming() {
            return Ok(None);
        }
        let Some(raw_partial) = engine.feed_frame(utterance_id, pcm_16k).await? else {
            return Ok(None);
        };
        if raw_partial.trim().is_empty() {
            return Ok(None);
        }

        let verdict = self.guard.sanitize_partial(&raw_partial, now_ms);
        if verdict.text.has_redactions() {
            self.bus.publish(MimirEvent::Guard(GuardEvent::SecretRedacted {
                utterance_id: Some(utterance_id.clone()),
                kinds: verdict.text.redactions().to_vec(),
                cooldown_armed_ms: verdict.arm_cooldown_ms,
            }));
        }

        // LocalAgreement-2 (`REQ-STT-05`, AC-055): the FULL hypothesis has
        // already been piped through `SpeechGuard` above; only now is it
        // split into the agreed prefix and the volatile tail, so a secret
        // straddling the boundary is redacted in both halves (`SPEC-11`).
        let (confirmed_prefix, volatile_tail, revision) =
            self.la2.stabilize(&self.guard, utterance_id, &verdict.text);

        let evt = TranscriptEvent::Partial {
            utterance_id: utterance_id.clone(),
            text: verdict.text,
            confirmed_prefix,
            volatile_tail,
            revision,
            emitted_at_ms: now_ms,
        };
        self.bus.publish(MimirEvent::Transcript(evt.clone()));
        Ok(Some(evt))
    }

    pub async fn on_speech_ended(
        &self,
        utterance_id: &UtteranceId,
        full_pcm_16k: &[f32],
        started_at_ms: i64,
        ended_at_ms: i64,
        mut audio_path: Option<PathBuf>,
    ) -> Result<TranscriptEvent> {
        // The utterance is concluding: drop its LocalAgreement-2 track so the
        // map stays bounded and a reused id cannot inherit stale agreements.
        self.la2.reset(utterance_id);

        let duration_ms = ((full_pcm_16k.len() as u64 * 1_000) / 16_000) as u32;
        if duration_ms < 300 {
            let evt = TranscriptEvent::Discarded {
                utterance_id: utterance_id.clone(),
                reason: DiscardReason::TooShort,
            };
            self.bus.publish(MimirEvent::Transcript(evt.clone()));
            return Ok(evt);
        }

        // Stage-2 spoken-language gate (`REQ-STT-05`, AC-054): reject
        // non-speech segments — coughs, laughter, desk bumps, steady music,
        // tonal bells — BEFORE Stage-3 full transcription, so adversarial
        // noise can never hallucinate a `Final`. Rejections share
        // `DiscardReason::HallucinationFiltered` (the v1.1 gate subsumes the
        // noise-hallucination role of the v1.0 filter).
        let gate = self.language_gate.read().expect("stt lock poisoned").clone();
        if gate.classify(full_pcm_16k) == SpokenLanguageDecision::NonSpeech {
            let feat = spoken_language_gate::analyze(full_pcm_16k);
            tracing::debug!(
                utterance_id = %utterance_id,
                gate = gate.id(),
                duration_ms,
                centroid_hz = feat.spectral_centroid_hz,
                dynamics_db = feat.envelope_dynamic_range_db,
                harmonicity = feat.mean_harmonicity,
                voiced_fraction = feat.voiced_fraction,
                syllabic_mod = feat.syllabic_modulation,
                "Stage-2 spoken-language gate discarded segment as NonSpeech"
            );
            let evt = TranscriptEvent::Discarded {
                utterance_id: utterance_id.clone(),
                reason: DiscardReason::HallucinationFiltered,
            };
            self.bus.publish(MimirEvent::Transcript(evt.clone()));
            return Ok(evt);
        }

        let engine = self.engine.read().expect("stt lock poisoned").clone();
        let raw_out = engine
            .finalize(utterance_id, full_pcm_16k, &self.hint_vocab)
            .await?;

        if raw_out.text.trim().is_empty() {
            let evt = TranscriptEvent::Discarded {
                utterance_id: utterance_id.clone(),
                reason: DiscardReason::Empty,
            };
            self.bus.publish(MimirEvent::Transcript(evt.clone()));
            return Ok(evt);
        }

        if is_hallucination(&raw_out.text, duration_ms) {
            let evt = TranscriptEvent::Discarded {
                utterance_id: utterance_id.clone(),
                reason: DiscardReason::HallucinationFiltered,
            };
            self.bus.publish(MimirEvent::Transcript(evt.clone()));
            return Ok(evt);
        }

        // Mandatory post-STT redaction chokepoint (`SPEC-11`, `REQ-GRD-01`).
        let verdict = self.guard.sanitize_final(&raw_out.text, ended_at_ms);
        if verdict.text.has_redactions() {
            self.bus.publish(MimirEvent::Guard(GuardEvent::SecretRedacted {
                utterance_id: Some(utterance_id.clone()),
                kinds: verdict.text.redactions().to_vec(),
                cooldown_armed_ms: verdict.arm_cooldown_ms,
            }));
        }
        if verdict.scrub_disk_audio {
            audio_path = None;
            self.bus
                .publish(MimirEvent::Guard(GuardEvent::ScrubUtteranceAudio {
                    utterance_id: utterance_id.clone(),
                }));
        }

        // Redact word-level timings if any redaction occurred so raw words never leak via `words`.
        let safe_words = if verdict.text.has_redactions() {
            Vec::new()
        } else {
            raw_out.words
        };

        self.store.record_utterance(
            utterance_id,
            started_at_ms,
            ended_at_ms,
            &verdict.text,
            engine.id(),
            None,
        )?;

        let evt = TranscriptEvent::Final {
            utterance_id: utterance_id.clone(),
            text: verdict.text,
            quarantined_secret: verdict.quarantine_utterance,
            language: raw_out.language,
            words: safe_words,
            started_at_ms,
            ended_at_ms,
            audio_path,
            engine_id: engine.id().to_string(),
            inference_ms: raw_out.inference_ms,
        };
        self.bus.publish(MimirEvent::Transcript(evt.clone()));
        Ok(evt)
    }
}

/// Deterministic offline/replay STT engine supporting streaming partials + scripted fixtures (`AC-005`, `AC-007`).
pub struct DeterministicLocalSttEngine {
    id: String,
    scripted: RwLock<HashMap<String, String>>,
    default_phrase: RwLock<String>,
}

impl DeterministicLocalSttEngine {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            scripted: RwLock::new(HashMap::new()),
            default_phrase: RwLock::new(String::new()),
        }
    }

    pub fn set_utterance_script(&self, utterance_id: &UtteranceId, transcript: impl Into<String>) {
        self.scripted
            .write()
            .expect("lock")
            .insert(utterance_id.as_str().to_string(), transcript.into());
    }

    pub fn set_default_phrase(&self, transcript: impl Into<String>) {
        *self.default_phrase.write().expect("lock") = transcript.into();
    }
}

#[async_trait]
impl SttEngine for DeterministicLocalSttEngine {
    fn id(&self) -> &str {
        &self.id
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    async fn feed_frame(
        &self,
        utterance_id: &UtteranceId,
        pcm_16k: &[f32],
    ) -> Result<Option<String>> {
        let rms = (pcm_16k.iter().map(|s| s * s).sum::<f32>() / (pcm_16k.len().max(1) as f32)).sqrt();
        if rms < 0.004 {
            return Ok(None);
        }
        let full = self
            .scripted
            .read()
            .expect("lock")
            .get(utterance_id.as_str())
            .cloned()
            .unwrap_or_else(|| self.default_phrase.read().expect("lock").clone());
        if full.is_empty() {
            return Ok(None);
        }
        let preview: String = full.split_whitespace().take(4).collect::<Vec<_>>().join(" ");
        Ok(Some(preview))
    }

    async fn finalize(
        &self,
        utterance_id: &UtteranceId,
        full_pcm_16k: &[f32],
        _hint_vocab: &[String],
    ) -> Result<RawSttOutput> {
        let rms = (full_pcm_16k.iter().map(|s| s * s).sum::<f32>()
            / (full_pcm_16k.len().max(1) as f32))
            .sqrt();
        let text = if let Some(s) = self
            .scripted
            .read()
            .expect("lock")
            .get(utterance_id.as_str())
            .cloned()
        {
            s
        } else if rms < 0.004 {
            String::new()
        } else {
            self.default_phrase.read().expect("lock").clone()
        };

        let words = text
            .split_whitespace()
            .enumerate()
            .map(|(idx, w)| WordTiming {
                word: w.to_string(),
                start_ms: (idx as u32) * 180,
                end_ms: (idx as u32 + 1) * 180,
                confidence: 0.96,
            })
            .collect();

        Ok(RawSttOutput {
            text,
            language: "en".to_string(),
            words,
            inference_ms: 18,
        })
    }
}

/// SHA-256 model integrity verifier (`REQ-STT-04`).
pub fn verify_model_sha256(path: &Path, expected_hex: &str) -> Result<()> {
    let bytes = std::fs::read(path)?;
    let digest = hex::encode(Sha256::digest(&bytes));
    if !digest.eq_ignore_ascii_case(expected_hex) {
        bail!(
            "Model SHA-256 mismatch for {}: expected {}, got {}",
            path.display(),
            expected_hex,
            digest
        );
    }
    Ok(())
}

/// Headphone-gated TTS wrapper enforcing `REQ-TTS-01` (never speak aloud during an unmuted meeting).
pub struct SafeTtsGate {
    inner: Arc<dyn TtsEngine>,
}

impl SafeTtsGate {
    pub fn new(inner: Arc<dyn TtsEngine>) -> Self {
        Self { inner }
    }

    pub async fn speak_if_safe(
        &self,
        text: &mimir_core::GuardedText,
        ctx: &SituationalContext,
        headphones_confirmed: bool,
    ) -> Result<Option<Vec<f32>>> {
        if !is_tts_allowed(ctx, headphones_confirmed) {
            return Ok(None);
        }
        Ok(Some(self.inner.synthesize_pcm16k(text).await?))
    }
}

#[cfg(feature = "local-onnx")]
pub mod onnx_parakeet {
    use super::*;
    use std::sync::Mutex;
    use transcribe_rs::onnx::parakeet::ParakeetModel;
    use transcribe_rs::onnx::Quantization;
    use transcribe_rs::{SpeechModel, TranscribeOptions};

    pub struct ParakeetCoreMlEngine {
        model: Mutex<ParakeetModel>,
    }

    impl ParakeetCoreMlEngine {
        pub fn load_int8(model_dir: &Path) -> Result<Self> {
            let model = ParakeetModel::load(&model_dir.to_path_buf(), &Quantization::Int8)
                .map_err(|e| anyhow::anyhow!("loading Parakeet INT8 model: {e}"))?;
            Ok(Self {
                model: Mutex::new(model),
            })
        }
    }

    #[async_trait]
    impl SttEngine for ParakeetCoreMlEngine {
        fn id(&self) -> &str {
            "parakeet-coreml"
        }

        fn supports_streaming(&self) -> bool {
            false
        }

        async fn feed_frame(
            &self,
            _utterance_id: &UtteranceId,
            _pcm_16k: &[f32],
        ) -> Result<Option<String>> {
            Ok(None)
        }

        async fn finalize(
            &self,
            _utterance_id: &UtteranceId,
            full_pcm_16k: &[f32],
            _hint_vocab: &[String],
        ) -> Result<RawSttOutput> {
            let t0 = std::time::Instant::now();
            let mut guard = self.model.lock().expect("parakeet mutex");
            let res = guard
                .transcribe(full_pcm_16k, &TranscribeOptions::default())
                .map_err(|e| anyhow::anyhow!("Parakeet transcribe error: {e}"))?;
            Ok(RawSttOutput {
                text: res.text,
                language: "en".to_string(),
                words: Vec::new(),
                inference_ms: t0.elapsed().as_millis() as u32,
            })
        }
    }
}

pub const DEFAULT_WHISPER_MODEL_FILENAME: &str = "ggml-base.en.bin";
pub const DEFAULT_WHISPER_MODEL_URL: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin";

/// Downloads `ggml-base.en.bin` (~142 MB) atomically into `models_dir` if not already cached (`REQ-STT-04`).
pub async fn ensure_default_whisper_model(models_dir: &Path) -> Result<PathBuf> {
    use tokio::io::AsyncWriteExt;

    tokio::fs::create_dir_all(models_dir).await?;
    let final_path = models_dir.join(DEFAULT_WHISPER_MODEL_FILENAME);
    if final_path.is_file() {
        if let Ok(meta) = tokio::fs::metadata(&final_path).await {
            if meta.len() > 50_000_000 {
                return Ok(final_path);
            }
        }
    }

    let tmp_path = models_dir.join(format!("{DEFAULT_WHISPER_MODEL_FILENAME}.part"));
    let client = reqwest::Client::new();
    let mut resp = client
        .get(DEFAULT_WHISPER_MODEL_URL)
        .send()
        .await?
        .error_for_status()?;

    let mut file = tokio::fs::File::create(&tmp_path).await?;
    while let Some(chunk) = resp.chunk().await? {
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);

    tokio::fs::rename(&tmp_path, &final_path).await?;
    Ok(final_path)
}

/// Trims excess leading dead-air from the 3s pre-roll buffer down to ~450 ms
/// before the first soft speech frame (`0.006` RMS ≈ `-44 dBFS`) so opening
/// consonants and quiet desk-distance words are preserved while Whisper stays
/// crisp.
pub fn trim_leading_dead_air(pcm_16k: &[f32]) -> &[f32] {
    let first_voiced = pcm_16k
        .chunks(512)
        .position(|fr| {
            let rms = (fr.iter().map(|s| s * s).sum::<f32>() / fr.len().max(1) as f32).sqrt();
            rms >= 0.006
        })
        .map(|idx| (idx * 512).saturating_sub(7_200))
        .unwrap_or(0);
    &pcm_16k[first_voiced..]
}

/// Applies gentle automatic gain normalization to quiet desk-distance speech
/// before local Whisper inference: lifts active speech (`>= 0.005` frame RMS)
/// toward `-24 dBFS` (`0.06` RMS), capped at `4.0x` (`+12 dB`) and `0.85` peak
/// so soft speech gains crispness without distorting louder voices or boosting
/// pure silence.
pub fn apply_gentle_speech_agc(pcm: &[f32]) -> Vec<f32> {
    apply_gentle_speech_agc_with_max_gain(pcm, 4.0)
}

/// Same as [`apply_gentle_speech_agc`] with a runtime-configurable maximum gain
/// multiplier (`1.0..=8.0`).
pub fn apply_gentle_speech_agc_with_max_gain(pcm: &[f32], max_gain: f32) -> Vec<f32> {
    let max_gain = max_gain.clamp(1.0, 8.0);
    let mut active_sq = 0.0f64;
    let mut active_n = 0usize;
    let mut peak = 0.0f32;
    for fr in pcm.chunks(512) {
        let rms = (fr.iter().map(|s| s * s).sum::<f32>() / fr.len().max(1) as f32).sqrt();
        if rms >= 0.005 {
            for &s in fr {
                active_sq += f64::from(s) * f64::from(s);
                peak = peak.max(s.abs());
            }
            active_n += fr.len();
        }
    }
    if active_n == 0 || peak < 1e-4 {
        return pcm.to_vec();
    }
    let active_rms = (active_sq / active_n as f64).sqrt() as f32;
    let target_gain = (0.06 / active_rms.max(1e-4)).clamp(1.0, max_gain);
    let safe_gain = target_gain.min(0.85 / peak);
    if (safe_gain - 1.0).abs() < 0.02 {
        return pcm.to_vec();
    }
    pcm.iter()
        .map(|&s| (s * safe_gain).clamp(-1.0, 1.0))
        .collect()
}

#[cfg(any(feature = "whisper-metal", feature = "whisper-cpu"))]
pub mod whisper_local {
    use super::*;
    use crate::spoken_language_gate::PortableSpokenLanguageGate;
    use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};
    use transcribe_rs::whisper_cpp::{WhisperEngine, WhisperInferenceParams, WhisperLoadParams};

    fn unix_ms_now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    /// Per-utterance streaming accumulator used to emit throttled live partial
    /// hypotheses during long utterances without starving `finalize`.
    struct PartialAccum {
        pcm: Vec<f32>,
        samples_since_decode: usize,
        last_touched_ms: i64,
    }

    /// Emit a live Whisper partial roughly every 1.2 s of new post-onset speech
    /// (~19,200 samples at 16 kHz). Short utterances (< 1.2 s) incur zero extra
    /// GPU passes and go straight to `finalize`.
    const PARTIAL_DECODE_STRIDE_SAMPLES: usize = 19_200;
    /// Cap buffered partial audio at 30 s (`max_utterance_ms` + pre-roll).
    const PARTIAL_MAX_BUFFER_SAMPLES: usize = 16_000 * 30;
    /// Keep at most 4 in-flight partial buffers so abandoned utterances can
    /// never leak memory.
    const PARTIAL_MAX_UTTERANCES: usize = 4;

    /// Apple Silicon Metal-accelerated local `whisper.cpp` STT engine (`SPEC-02`).
    ///
    /// Designed for ultra-low idle memory, 0% idle GPU power, and live
    /// feedback during long utterances:
    /// - Starts **unloaded** via `new_lazy` (~0 MB Metal VRAM, 0 GPU residency sets).
    /// - Loads on demand in ~80 ms on Apple Silicon once speech is confirmed.
    /// - Emits throttled (~1.2 s) Stage-2-gated live partials during long
    ///   monologues using `try_lock` so `finalize` is never blocked; short
    ///   utterances (< 1.2 s) incur zero extra GPU passes.
    /// - Automatically drops `WhisperEngine` (reclaiming ~330 MB unified memory + Metal buffers)
    ///   after `idle_timeout_ms` of silence.
    pub struct WhisperLocalSttEngine {
        model_path: PathBuf,
        engine: Arc<Mutex<Option<WhisperEngine>>>,
        last_used_ms: Arc<AtomicI64>,
        partial_buffers: Arc<Mutex<HashMap<String, PartialAccum>>>,
        partial_gate: PortableSpokenLanguageGate,
        agc_max_gain_x100: Arc<AtomicU32>,
        partial_stride_ms: Arc<AtomicU32>,
    }

    impl WhisperLocalSttEngine {
        /// Creates a lazy-loading engine handle without allocating Metal GPU buffers at startup.
        pub fn new_lazy(model_path: &Path) -> Result<Self> {
            if !model_path.is_file() {
                bail!("Whisper model file not found: {}", model_path.display());
            }
            Ok(Self {
                model_path: model_path.to_path_buf(),
                engine: Arc::new(Mutex::new(None)),
                last_used_ms: Arc::new(AtomicI64::new(0)),
                partial_buffers: Arc::new(Mutex::new(HashMap::new())),
                partial_gate: PortableSpokenLanguageGate::new(),
                agc_max_gain_x100: Arc::new(AtomicU32::new(400)),
                partial_stride_ms: Arc::new(AtomicU32::new(1_200)),
            })
        }

        /// Eagerly loads the Whisper model into Metal GPU memory immediately.
        pub fn load(model_path: &Path) -> Result<Self> {
            let eng = Self::new_lazy(model_path)?;
            {
                let mut guard = eng.engine.lock().expect("whisper mutex");
                *guard = Some(Self::load_inner(&eng.model_path)?);
            }
            eng.last_used_ms.store(unix_ms_now(), Ordering::Relaxed);
            Ok(eng)
        }

        fn load_inner(model_path: &Path) -> Result<WhisperEngine> {
            let params = WhisperLoadParams {
                use_gpu: cfg!(feature = "whisper-metal"),
                flash_attn: true,
                ..Default::default()
            };
            WhisperEngine::load_with_params(model_path, params).map_err(|e| {
                anyhow::anyhow!("loading Whisper Metal model {}: {e}", model_path.display())
            })
        }
    }

    #[async_trait]
    impl SttEngine for WhisperLocalSttEngine {
        fn id(&self) -> &str {
            if cfg!(feature = "whisper-metal") {
                "whisper-metal"
            } else {
                "whisper-cpu"
            }
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        async fn feed_frame(
            &self,
            utterance_id: &UtteranceId,
            pcm_16k: &[f32],
        ) -> Result<Option<String>> {
            let stride_ms = self.partial_stride_ms.load(Ordering::Relaxed);
            if stride_ms == 0 {
                return Ok(None);
            }
            let stride_samples = ((stride_ms as usize) * 16).max(PARTIAL_DECODE_STRIDE_SAMPLES / 3);
            let now = unix_ms_now();
            let snapshot_pcm = {
                let mut map = self.partial_buffers.lock().expect("partial_buffers mutex");
                let key = utterance_id.as_str().to_string();
                let is_new = !map.contains_key(&key);
                if is_new && map.len() >= PARTIAL_MAX_UTTERANCES {
                    if let Some(oldest) = map
                        .iter()
                        .min_by_key(|(_, acc)| acc.last_touched_ms)
                        .map(|(k, _)| k.clone())
                    {
                        map.remove(&oldest);
                    }
                }
                let entry = map.entry(key).or_insert_with(|| PartialAccum {
                    pcm: Vec::with_capacity(16_000 * 6),
                    samples_since_decode: 0,
                    last_touched_ms: now,
                });
                entry.pcm.extend_from_slice(pcm_16k);
                if entry.pcm.len() > PARTIAL_MAX_BUFFER_SAMPLES {
                    let drop_n = entry.pcm.len() - PARTIAL_MAX_BUFFER_SAMPLES;
                    entry.pcm.drain(..drop_n);
                }
                entry.last_touched_ms = now;
                // The first chunk (`seq == 0`) carries the 3s pre-roll + onset;
                // start counting live post-onset audio from subsequent frames.
                if !is_new {
                    entry.samples_since_decode += pcm_16k.len();
                }
                if entry.samples_since_decode >= stride_samples {
                    entry.samples_since_decode = 0;
                    Some(entry.pcm.clone())
                } else {
                    None
                }
            };

            let Some(accum_pcm) = snapshot_pcm else {
                return Ok(None);
            };
            let trimmed = trim_leading_dead_air(&accum_pcm);
            let duration_ms = ((trimmed.len() as u64 * 1_000) / 16_000) as u32;
            if duration_ms < 500 || self.partial_gate.classify(trimmed) == SpokenLanguageDecision::NonSpeech {
                return Ok(None);
            }
            let max_gain = self.agc_max_gain_x100.load(Ordering::Relaxed) as f32 / 100.0;
            let boosted = apply_gentle_speech_agc_with_max_gain(trimmed, max_gain);
            let engine_arc = self.engine.clone();
            let model_path = self.model_path.clone();
            let last_used = self.last_used_ms.clone();

            let maybe_text = tokio::task::spawn_blocking(move || -> Result<Option<String>> {
                // Non-blocking lock: if `finalize` or another pass owns the GPU,
                // skip this preview tick rather than queueing behind it.
                let Ok(mut guard) = engine_arc.try_lock() else {
                    return Ok(None);
                };
                if guard.is_none() {
                    tracing::info!(
                        "Lazy-loading Apple Metal Whisper STT model on live speech: {}",
                        model_path.display()
                    );
                    *guard = Some(Self::load_inner(&model_path)?);
                }
                let params = WhisperInferenceParams {
                    language: Some("en".to_string()),
                    ..Default::default()
                };
                let engine = guard.as_mut().expect("whisper engine initialized");
                let res = engine
                    .transcribe_with(&boosted, &params)
                    .map_err(|e| anyhow::anyhow!("Whisper partial error: {e}"))?;
                last_used.store(unix_ms_now(), Ordering::Relaxed);
                let text = res.text.trim().to_string();
                if text.is_empty() || is_hallucination(&text, duration_ms) {
                    Ok(None)
                } else {
                    Ok(Some(text))
                }
            })
            .await
            .map_err(|e| anyhow::anyhow!("Whisper partial blocking worker failed: {e}"))??;

            Ok(maybe_text)
        }

        async fn finalize(
            &self,
            utterance_id: &UtteranceId,
            full_pcm_16k: &[f32],
            hint_vocab: &[String],
        ) -> Result<RawSttOutput> {
            {
                let mut map = self.partial_buffers.lock().expect("partial_buffers mutex");
                map.remove(utterance_id.as_str());
            }
            let t0 = std::time::Instant::now();
            let max_gain = self.agc_max_gain_x100.load(Ordering::Relaxed) as f32 / 100.0;
            let trimmed = apply_gentle_speech_agc_with_max_gain(trim_leading_dead_air(full_pcm_16k), max_gain);
            let prompt = (!hint_vocab.is_empty()).then(|| hint_vocab.join(", "));
            let engine_arc = self.engine.clone();
            let model_path = self.model_path.clone();
            let last_used = self.last_used_ms.clone();

            // Offload synchronous C++ Metal inference (and lazy model load) onto
            // Tokio's blocking pool so async event/IPC/search tasks never stall.
            let text = tokio::task::spawn_blocking(move || -> Result<String> {
                let params = WhisperInferenceParams {
                    language: Some("en".to_string()),
                    initial_prompt: prompt,
                    ..Default::default()
                };
                let mut guard = engine_arc.lock().expect("whisper mutex");
                if guard.is_none() {
                    tracing::info!(
                        "Lazy-loading Apple Metal Whisper STT model on speech: {}",
                        model_path.display()
                    );
                    *guard = Some(Self::load_inner(&model_path)?);
                }
                let engine = guard.as_mut().expect("whisper engine initialized");
                let res = engine
                    .transcribe_with(&trimmed, &params)
                    .map_err(|e| anyhow::anyhow!("Whisper finalize error: {e}"))?;
                last_used.store(unix_ms_now(), Ordering::Relaxed);
                Ok(res.text.trim().to_string())
            })
            .await
            .map_err(|e| anyhow::anyhow!("Whisper blocking worker failed: {e}"))??;

            Ok(RawSttOutput {
                text,
                language: "en".to_string(),
                words: Vec::new(),
                inference_ms: t0.elapsed().as_millis() as u32,
            })
        }

        fn unload_if_idle(&self, now_ms: i64, idle_timeout_ms: i64) -> bool {
            if let Ok(mut map) = self.partial_buffers.try_lock() {
                map.retain(|_, acc| now_ms.saturating_sub(acc.last_touched_ms) < 60_000);
            }
            let last = self.last_used_ms.load(Ordering::Relaxed);
            if last == 0 || now_ms.saturating_sub(last) < idle_timeout_ms {
                return false;
            }
            if let Ok(mut guard) = self.engine.try_lock() {
                if guard.take().is_some() {
                    self.last_used_ms.store(0, Ordering::Relaxed);
                    tracing::info!(
                        "Unloaded idle Apple Metal Whisper model after {}s silence (reclaimed ~330 MB GPU/RAM)",
                        idle_timeout_ms / 1_000
                    );
                    return true;
                }
            }
            false
        }

        fn apply_runtime_tuning(&self, tuning: &mimir_core::RuntimeAudioTuning) {
            let clean = tuning.sanitized();
            self.agc_max_gain_x100
                .store((clean.agc_max_gain * 100.0).round() as u32, Ordering::Relaxed);
            self.partial_stride_ms
                .store(clean.partial_stride_ms, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn filters_hallucinations_swaps_engines_and_guards_secrets_ac005_ac006_ac007_ac031() {
        let store = MimirStore::open_in_memory().unwrap();
        let bus = EventBus::default();
        let guard = Arc::new(SpeechGuard::default());
        let eng_a = Arc::new(DeterministicLocalSttEngine::new("parakeet-coreml"));
        let coord = SttCoordinator::new(
            eng_a.clone(),
            guard,
            store,
            bus.clone(),
            vec!["Mimir".to_string()],
        );

        let pcm = vec![0.12f32; 16_000]; // 1.0s voiced audio

        // 1. Hallucination phrase rejected (`AC-006`).
        let utt_hal = UtteranceId::new();
        eng_a.set_utterance_script(&utt_hal, "Thank you for watching.");
        let res_hal = coord
            .on_speech_ended(&utt_hal, &pcm, 0, 1_000, None)
            .await
            .unwrap();
        assert!(matches!(
            res_hal,
            TranscriptEvent::Discarded {
                reason: DiscardReason::HallucinationFiltered,
                ..
            }
        ));

        // 2. Streaming partial + final with secret PIN scrubbed before leaving STT (`AC-005`, `AC-031`).
        let utt_pin = UtteranceId::new();
        eng_a.set_utterance_script(&utt_pin, "My PIN is four eight two nine");
        let mut rx = bus.subscribe();
        let fin = coord
            .on_speech_ended(
                &utt_pin,
                &pcm,
                2_000,
                3_000,
                Some(PathBuf::from("/tmp/seg.ogg")),
            )
            .await
            .unwrap();
        if let TranscriptEvent::Final {
            text, audio_path, ..
        } = fin
        {
            assert!(text.as_str().contains("[REDACTED:PIN]"));
            assert!(!text.as_str().contains("four eight"));
            assert!(audio_path.is_none()); // Cleared on secret scrub!
        } else {
            panic!("expected Final");
        }

        let mut saw_scrub_event = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, MimirEvent::Guard(GuardEvent::ScrubUtteranceAudio { .. })) {
                saw_scrub_event = true;
            }
        }
        assert!(saw_scrub_event);

        // 3. Hot-swap engine (`AC-007`).
        let eng_b = Arc::new(DeterministicLocalSttEngine::new("whisper-metal"));
        eng_b.set_default_phrase("Mimir, show me Dioxus docs");
        coord.swap_engine(eng_b);
        assert_eq!(coord.active_engine_id(), "whisper-metal");
    }

    /// Deterministic xorshift64* pseudo-noise (shared with the gate tests).
    struct TestNoise {
        state: u64,
    }

    impl TestNoise {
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

    #[tokio::test]
    async fn stage2_gate_rejects_noise_segments_before_stage3_ac054() {
        let store = MimirStore::open_in_memory().unwrap();
        let bus = EventBus::default();
        let guard = Arc::new(SpeechGuard::default());
        let eng = Arc::new(DeterministicLocalSttEngine::new("parakeet-coreml"));
        let coord = SttCoordinator::new(
            eng.clone(),
            guard,
            store,
            bus.clone(),
            vec!["Mimir".to_string()],
        );

        // 1.5 s of broadband noise: VAD-segmentable energy, no language
        // structure. The engine is scripted with a phrase that the v1.0
        // hallucination filter would LET THROUGH ("thank you"), proving the
        // Stage-2 gate sits in front of Stage-3 (never transcribed at all).
        let mut rng = TestNoise { state: 0x5EED_C0DE };
        let noise_pcm: Vec<f32> = (0..24_000).map(|_| 0.2 * rng.next_f32()).collect();
        let utt = UtteranceId::new();
        eng.set_utterance_script(&utt, "thank you");
        let evt = coord
            .on_speech_ended(&utt, &noise_pcm, 0, 1_500, None)
            .await
            .unwrap();
        assert!(matches!(
            evt,
            TranscriptEvent::Discarded {
                reason: DiscardReason::HallucinationFiltered,
                ..
            }
        ));

        // The same scripted phrase through *voiced* PCM still finalizes: the
        // gate must not break the speech path.
        let utt2 = UtteranceId::new();
        eng.set_utterance_script(&utt2, "thank you");
        let voiced_pcm = vec![0.12f32; 16_000];
        let evt2 = coord
            .on_speech_ended(&utt2, &voiced_pcm, 2_000, 3_000, None)
            .await
            .unwrap();
        assert!(matches!(evt2, TranscriptEvent::Final { .. }));
    }

    #[tokio::test]
    async fn local_agreement_two_stabilizes_partials_ac055() {
        let store = MimirStore::open_in_memory().unwrap();
        let bus = EventBus::default();
        let guard = Arc::new(SpeechGuard::default());
        let eng = Arc::new(DeterministicLocalSttEngine::new("parakeet-coreml"));
        let coord = SttCoordinator::new(
            eng.clone(),
            guard,
            store,
            bus,
            vec!["Mimir".to_string()],
        );

        let utt = UtteranceId::new();
        let voiced = vec![0.12f32; 16_000];

        // Emission 1: full hypothesis is volatile; nothing confirmed yet.
        eng.set_utterance_script(&utt, "ask not");
        let p1 = coord
            .on_audio_frame(&utt, &voiced[..512], 1_000)
            .await
            .unwrap()
            .expect("partial");
        match p1 {
            TranscriptEvent::Partial {
                text,
                confirmed_prefix,
                volatile_tail,
                revision,
                ..
            } => {
                assert_eq!(text.as_str(), "ask not");
                assert_eq!(confirmed_prefix.as_str(), "");
                assert_eq!(volatile_tail.as_str(), "ask not");
                assert_eq!(revision, 1);
            }
            other => panic!("expected Partial, got {other:?}"),
        }

        // Emission 2: "ask not" -> "ask not watch": the agreed prefix is
        // confirmed, the flickering tail stays volatile (`AC-055`).
        eng.set_utterance_script(&utt, "ask not watch");
        let p2 = coord
            .on_audio_frame(&utt, &voiced[..512], 1_032)
            .await
            .unwrap()
            .expect("partial");
        match p2 {
            TranscriptEvent::Partial {
                text,
                confirmed_prefix,
                volatile_tail,
                revision,
                ..
            } => {
                assert_eq!(text.as_str(), "ask not watch");
                assert_eq!(confirmed_prefix.as_str(), "ask not");
                assert_eq!(volatile_tail.as_str(), "watch");
                assert_eq!(revision, 2);
            }
            other => panic!("expected Partial, got {other:?}"),
        }

        // Emission 3: "watch" -> "what" flicker rewrites ONLY the tail.
        eng.set_utterance_script(&utt, "ask not what");
        let p3 = coord
            .on_audio_frame(&utt, &voiced[..512], 1_064)
            .await
            .unwrap()
            .expect("partial");
        match p3 {
            TranscriptEvent::Partial {
                text,
                confirmed_prefix,
                volatile_tail,
                ..
            } => {
                assert_eq!(text.as_str(), "ask not what");
                assert_eq!(confirmed_prefix.as_str(), "ask not");
                assert_eq!(volatile_tail.as_str(), "what");
            }
            other => panic!("expected Partial, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn secrets_straddling_the_prefix_tail_boundary_stay_redacted_ac055() {
        let store = MimirStore::open_in_memory().unwrap();
        let bus = EventBus::default();
        let guard = Arc::new(SpeechGuard::default());
        let eng = Arc::new(DeterministicLocalSttEngine::new("parakeet-coreml"));
        let coord = SttCoordinator::new(eng.clone(), guard, store, bus, vec![]);

        let voiced = vec![0.12f32; 16_000];

        // --- Utterance A: the PIN cue fires mid-stream, arming the guard's
        // 8 s sensitive-cooldown window. The next partial arrives INSIDE that
        // window with raw digits in the streamed hypothesis: the guard masks
        // the entire hypothesis, so no field may carry a raw secret token.
        let utt_a = UtteranceId::new();
        eng.set_utterance_script(&utt_a, "mimir my pin is");
        let p1 = coord
            .on_audio_frame(&utt_a, &voiced[..512], 10_000)
            .await
            .unwrap()
            .expect("partial 1");
        match &p1 {
            TranscriptEvent::Partial {
                text,
                confirmed_prefix,
                revision,
                ..
            } => {
                assert_eq!(*revision, 1);
                assert_eq!(confirmed_prefix.as_str(), ""); // first emission
                assert!(text.as_str().contains("[REDACTED:PIN]"), "got {}", text.as_str());
            }
            other => panic!("expected Partial, got {other:?}"),
        }

        eng.set_utterance_script(&utt_a, "mimir my pin seven three one five");
        let p2 = coord
            .on_audio_frame(&utt_a, &voiced[..512], 10_032)
            .await
            .unwrap()
            .expect("partial 2");
        match &p2 {
            TranscriptEvent::Partial {
                text,
                confirmed_prefix,
                volatile_tail,
                revision,
                ..
            } => {
                assert_eq!(*revision, 2);
                for field in [text.as_str(), confirmed_prefix.as_str(), volatile_tail.as_str()] {
                    assert!(!field.contains("seven"), "leak in {field:?}");
                    assert!(!field.contains("three"), "leak in {field:?}");
                    assert!(!field.contains("one five"), "leak in {field:?}");
                    assert!(
                        field.is_empty() || field.contains("[REDACTED:"),
                        "unmasked field {field:?}"
                    );
                }
            }
            other => panic!("expected Partial, got {other:?}"),
        }

        // --- Utterance B: once the cooldown expires the cue re-fires on the
        // FULL hypothesis *before* the LocalAgreement-2 split, so it is the
        // placeholder — not a raw digit — that gets confirmed into the
        // prefix (guard-before-split, `SPEC-11`). The raw previews disagree
        // after "mimir my pin" ("is" vs "seven"); only the guarded texts
        // agree through the placeholder.
        let utt_b = UtteranceId::new();
        eng.set_utterance_script(&utt_b, "mimir my pin is");
        let p3 = coord
            .on_audio_frame(&utt_b, &voiced[..512], 30_000)
            .await
            .unwrap()
            .expect("partial 3");
        match &p3 {
            TranscriptEvent::Partial {
                text, confirmed_prefix, ..
            } => {
                assert_eq!(confirmed_prefix.as_str(), "");
                assert!(text.as_str().contains("[REDACTED:PIN]"), "got {}", text.as_str());
            }
            other => panic!("expected Partial, got {other:?}"),
        }

        eng.set_utterance_script(&utt_b, "mimir my pin seven three one five");
        let p4 = coord
            .on_audio_frame(&utt_b, &voiced[..512], 39_500)
            .await
            .unwrap()
            .expect("partial 4");
        match &p4 {
            TranscriptEvent::Partial {
                text,
                confirmed_prefix,
                volatile_tail,
                revision,
                ..
            } => {
                assert_eq!(*revision, 2);
                // Had the split run on the RAW hypothesis, the prefix would
                // be "mimir my pin" and the raw digit "seven" would leak into
                // the volatile tail.
                assert!(
                    confirmed_prefix.as_str().contains("[REDACTED:PIN]"),
                    "prefix={}",
                    confirmed_prefix.as_str()
                );
                for field in [text.as_str(), confirmed_prefix.as_str(), volatile_tail.as_str()] {
                    assert!(!field.contains("seven"), "leak in {field:?}");
                    assert!(!field.contains("three"), "leak in {field:?}");
                    assert!(!field.contains("one five"), "leak in {field:?}");
                    assert!(
                        field.is_empty() || field.contains("[REDACTED:"),
                        "unmasked field {field:?}"
                    );
                }
            }
            other => panic!("expected Partial, got {other:?}"),
        }
    }

    #[test]
    fn gentle_speech_agc_lifts_quiet_desk_speech_without_clipping() {
        // Quiet desk speech (~ -37 dBFS / 0.014 RMS, peak 0.02) gets cleanly lifted toward 0.06 RMS.
        let quiet: Vec<f32> = (0..2_048)
            .map(|i| 0.02 * (2.0 * std::f32::consts::PI * 220.0 * i as f32 / 16_000.0).sin())
            .collect();
        let lifted = apply_gentle_speech_agc(&quiet);
        let quiet_rms = (quiet.iter().map(|s| s * s).sum::<f32>() / quiet.len() as f32).sqrt();
        let lifted_rms = (lifted.iter().map(|s| s * s).sum::<f32>() / lifted.len() as f32).sqrt();
        assert!(
            lifted_rms > quiet_rms * 3.0 && lifted_rms <= 0.07,
            "quiet={quiet_rms:.4} lifted={lifted_rms:.4}"
        );
        assert!(lifted.iter().all(|s| s.abs() <= 0.86));

        // Pure room silence (< 0.005 RMS) is left completely untouched (never amplified).
        let silence = vec![0.001f32; 2_048];
        assert_eq!(apply_gentle_speech_agc(&silence), silence);
    }
}
