//! `mimir-stt`: Pluggable local-first Speech-to-Text (`SPEC-02`) and forward-compatible
//! headphone-gated TTS (`REQ-TTS-01`), strictly piped through `mimir-guard` (`SPEC-11`)
//! so raw unscreened STT strings NEVER leave this crate (`AC-005`–`AC-007`, `AC-031`–`AC-034`).
//!
//! [`SttModelRegistry`] (`REQ-STT-04`) materializes local model artifacts — cached lookup,
//! streaming SHA-256 verification, and atomic `.part` downloads with self-healing.

use anyhow::{bail, Result};
use async_trait::async_trait;
use mimir_core::{
    DiscardReason, EventBus, GuardEvent, GuardedText, MimirEvent, MimirStore, RawSttOutput,
    SituationalContext, SttEngine, TranscriptEvent, TtsEngine, UtteranceId, WordTiming,
    is_tts_allowed,
};
use mimir_guard::SpeechGuard;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

pub mod registry;
pub use registry::{
    ModelArtifactKind, ModelArtifactSpec, ModelFetcher, ReqwestModelFetcher, SttModelRegistry,
    PARAKEET_TDT_V3_INT8_APPROX_BYTES, PARAKEET_TDT_V3_INT8_DIR, PARAKEET_TDT_V3_INT8_REQUIRED_FILES,
    PARAKEET_TDT_V3_INT8_URL, WHISPER_GGML_BASE_EN_BYTES, WHISPER_GGML_BASE_EN_FILENAME,
    WHISPER_GGML_BASE_EN_SHA256, WHISPER_GGML_BASE_EN_URL,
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
pub struct SttCoordinator {
    engine: RwLock<Arc<dyn SttEngine>>,
    guard: Arc<SpeechGuard>,
    store: MimirStore,
    bus: EventBus,
    hint_vocab: Vec<String>,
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
        }
    }

    /// Hot-swap STT engine (`parakeet-coreml`, `whisper-metal`, `replay`) at runtime (`AC-007`).
    pub fn swap_engine(&self, new_engine: Arc<dyn SttEngine>) {
        *self.engine.write().expect("stt lock poisoned") = new_engine;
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

        let evt = TranscriptEvent::Partial {
            utterance_id: utterance_id.clone(),
            text: verdict.text,
            // v1.0 emits unstabilized partials: the full hypothesis lives in `text`
            // and the `LocalAgreement-2` fields stay empty (`REQ-STT-05`, `SPEC-02`).
            confirmed_prefix: GuardedText::default(),
            volatile_tail: GuardedText::default(),
            revision: 0,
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
        let duration_ms = ((full_pcm_16k.len() as u64 * 1_000) / 16_000) as u32;
        if duration_ms < 300 {
            let evt = TranscriptEvent::Discarded {
                utterance_id: utterance_id.clone(),
                reason: DiscardReason::TooShort,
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

#[cfg(any(feature = "whisper-metal", feature = "whisper-cpu"))]
pub mod whisper_local {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};
    use transcribe_rs::whisper_cpp::{WhisperEngine, WhisperInferenceParams, WhisperLoadParams};

    fn unix_ms_now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    /// Apple Silicon Metal-accelerated local `whisper.cpp` STT engine (`SPEC-02`).
    ///
    /// Designed for ultra-low idle memory and 0% idle GPU power:
    /// - Starts **unloaded** via `new_lazy` (~0 MB Metal VRAM, 0 GPU residency sets).
    /// - Loads on demand in ~80 ms on Apple Silicon when speech actually finishes.
    /// - Runs a single crisp finalized inference per utterance (no redundant mid-utterance GPU loops).
    /// - Automatically drops `WhisperEngine` (reclaiming ~330 MB unified memory + Metal buffers)
    ///   after `idle_timeout_ms` of silence.
    pub struct WhisperLocalSttEngine {
        model_path: PathBuf,
        engine: Mutex<Option<WhisperEngine>>,
        last_used_ms: AtomicI64,
    }

    impl WhisperLocalSttEngine {
        /// Creates a lazy-loading engine handle without allocating Metal GPU buffers at startup.
        pub fn new_lazy(model_path: &Path) -> Result<Self> {
            if !model_path.is_file() {
                bail!("Whisper model file not found: {}", model_path.display());
            }
            Ok(Self {
                model_path: model_path.to_path_buf(),
                engine: Mutex::new(None),
                last_used_ms: AtomicI64::new(0),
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
            // Single-pass finalized decode avoids 4-5x redundant GPU beam searches during speech.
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
            hint_vocab: &[String],
        ) -> Result<RawSttOutput> {
            let t0 = std::time::Instant::now();
            // Trim excess leading dead-air from the 3s pre-roll buffer down to ~350ms before speech
            // so Whisper beam search stays crisp and never hits single-timestamp chunk skips.
            let first_voiced = full_pcm_16k
                .chunks(512)
                .position(|fr| {
                    let rms = (fr.iter().map(|s| s * s).sum::<f32>() / fr.len().max(1) as f32).sqrt();
                    rms >= 0.012
                })
                .map(|idx| (idx * 512).saturating_sub(5_600))
                .unwrap_or(0);
            let trimmed = &full_pcm_16k[first_voiced..];

            let prompt = (!hint_vocab.is_empty()).then(|| hint_vocab.join(", "));
            let params = WhisperInferenceParams {
                language: Some("en".to_string()),
                initial_prompt: prompt,
                ..Default::default()
            };
            let mut guard = self.engine.lock().expect("whisper mutex");
            if guard.is_none() {
                tracing::info!(
                    "Lazy-loading Apple Metal Whisper STT model on speech: {}",
                    self.model_path.display()
                );
                *guard = Some(Self::load_inner(&self.model_path)?);
            }
            let engine = guard.as_mut().expect("whisper engine initialized");
            let res = engine
                .transcribe_with(trimmed, &params)
                .map_err(|e| anyhow::anyhow!("Whisper finalize error: {e}"))?;
            self.last_used_ms.store(unix_ms_now(), Ordering::Relaxed);

            Ok(RawSttOutput {
                text: res.text.trim().to_string(),
                language: "en".to_string(),
                words: Vec::new(),
                inference_ms: t0.elapsed().as_millis() as u32,
            })
        }

        fn unload_if_idle(&self, now_ms: i64, idle_timeout_ms: i64) -> bool {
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
}
