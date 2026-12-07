//! Scenario driver: wires the exact production crate pipeline and replays
//! corpus audio through it, mirroring the `mimir-app` coordinator flow
//! (`push_samples` -> segment completion -> `on_speech_ended` -> classify ->
//! brain ingest) with a deterministic scripted STT profile.
//!
//! Measurement hygiene (`SPEC-12`):
//! - All corpus WAV audio is decoded BEFORE the silence-CPU measurement
//!   window opens, so `silence_cpu_us_per_sec` covers only the product
//!   pipeline (the harness's own `hound` decode is scaffolding, not product
//!   cost — profiled 2026-12 at ~535 of the measured ~569 us/s).
//! - Stage-3 full-STT reaches are counted at the `SttEngine::finalize`
//!   boundary via [`Stage3CountingStt`], so `noise_stt_leak_rate` measures
//!   post-gate leakage (W1 earshot cascade / W2 spoken-language gate /
//!   `TooShort` rejections upstream of the engine are never counted).

use crate::corpus::Corpus;
use crate::scenario::{ScenarioFile, ScenarioKind, UtteranceScript};
use anyhow::{Context as _, Result};
use async_trait::async_trait;
use mimir_actions::{PolicyGate, RecordingActionExecutor};
use mimir_audio::{CompletedSegment, EnergySpectralVad, SpeechSegmentPipeline, StreamingResampler};
use mimir_brain::{LlmRouter, LocalHeuristicLlmProvider, SlidingWindowBrain};
use mimir_connectors::{GoogleWorkspaceCrateConnector, GwsTransportBackend};
use mimir_context::ContextEngine;
use mimir_core::config::{ActionsConfig, AudioConfig, BrainConfig};
use mimir_core::{
    ActionOutcome, AudioEvent, BrainEvent, ContextConnector, EventBus, GuardEvent, GuardedText,
    MeetingPlatform, MimirEvent, MimirStore, MuteState, PartialContextSignal, RawSttOutput,
    SignalConfidence, SkillEvent, SttEngine, TranscriptEvent, UtteranceId,
};
use mimir_guard::SpeechGuard;
use mimir_skills::{SkillRegistry, SkillRunner};
use mimir_stt::{DeterministicLocalSttEngine, SttCoordinator};
use serde_json::json;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Deterministic Google Workspace transport mock (mirrors the harness mock):
/// serves one spreadsheet hit for Drive file searches so skill dispatch and
/// connector prefetch run hermetically with zero network.
struct EvalGwsMock;

#[async_trait]
impl GwsTransportBackend for EvalGwsMock {
    fn is_authenticated(&self, _config_dir: &Path) -> bool {
        true
    }

    async fn get_json(
        &self,
        _config_dir: &Path,
        service_alias: &str,
        url: &str,
        _query_params: &[(&str, String)],
    ) -> Result<serde_json::Value> {
        let _ = google_workspace::services::resolve_service(service_alias)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if url.contains("/drive/v3/files") {
            Ok(json!({
                "files": [{
                    "id": "sheet_enablement_1",
                    "name": "H1/Q3 Enablement Matrix",
                    "mimeType": "application/vnd.google-apps.spreadsheet",
                    "webViewLink": "https://docs.google.com/spreadsheets/d/sheet_enablement_1"
                }]
            }))
        } else {
            Ok(json!({}))
        }
    }
}

/// Total corpus WAV decodes performed by the harness (measurement
/// scaffolding, not product cost). The silence-CPU window snapshots this
/// counter at open and close so per-scenario evidence and tests can prove
/// no harness decode ran inside the measured window (`SPEC-12` §3 fix).
static CORPUS_DECODES: AtomicU64 = AtomicU64::new(0);

/// Harness corpus decode count so far (monotonic across the process).
pub fn corpus_decode_count() -> u64 {
    CORPUS_DECODES.load(Ordering::Relaxed)
}

/// Raw corpus WAV at its native sample rate, mono f32 (the eval exercises the
/// production `StreamingResampler` itself rather than pre-resampling).
fn load_wav_native_rate(path: &Path) -> Result<(u32, Vec<f32>)> {
    CORPUS_DECODES.fetch_add(1, Ordering::Relaxed);
    let mut reader =
        hound::WavReader::open(path).with_context(|| format!("opening wav {}", path.display()))?;
    let spec = reader.spec();
    let ch = usize::from(spec.channels.max(1));
    let samples: Vec<f32> = match spec.sample_format {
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
        samples
    } else {
        samples
            .chunks(ch)
            .map(|fr| fr.iter().sum::<f32>() / (fr.len() as f32))
            .collect()
    };
    Ok((spec.sample_rate, mono))
}

/// One stream unit's corpus audio, decoded to native-rate mono f32 ahead of
/// any measured window (harness scaffolding, not product cost).
struct PredecodedUnit {
    sample_rate: u32,
    samples: Vec<f32>,
}

/// Decode every stream unit's WAV up front, BEFORE the silence-CPU
/// measurement window opens (`SPEC-12` §3 fix, profiled 2026-12): the
/// harness's own corpus decode (`hound`) previously ran INSIDE the measured
/// window and contributed ~535 of the measured ~569 us/s, while the product's
/// real steady-silence cost is ~34 us/s with zero decoder calls across 60 s
/// of silence. Pre-decoding keeps the window covering only the product
/// pipeline (resampler -> VAD -> segmenter -> STT -> guard -> brain).
fn preload_stream_audio(corpus: &Corpus, scen: &ScenarioFile) -> Result<Vec<PredecodedUnit>> {
    scen.stream
        .iter()
        .map(|unit| {
            let path = corpus.unit_path(&unit.unit);
            let (sample_rate, samples) = load_wav_native_rate(&path)
                .with_context(|| format!("loading corpus unit {}", unit.unit))?;
            Ok(PredecodedUnit {
                sample_rate,
                samples,
            })
        })
        .collect()
}

/// Stage-3 counting adapter around the deterministic replay engine.
///
/// `SPEC-12` §3 defines `noise_stt_leak_rate` as the fraction of ESC-50
/// non-speech clips whose audio *reaches Stage 3 full STT*. The harness
/// previously proxied that with pre-gate VAD segment completions in
/// `mimir-audio`, which sit upstream of the W1 earshot cascade and the W2
/// spoken-language gate: segments those gates reject are discarded without
/// ever invoking the STT engine, yet still completed a VAD segment, so the
/// proxy could not measure real leakage.
///
/// The `SttCoordinator` drives this wrapper in place of the raw replay
/// engine; it records every utterance whose `finalize()` — the Stage-3
/// full-transcription entry point — is actually invoked. Pre-gate
/// rejections (W1 cascade withholds, the W2 language gate, `TooShort`)
/// return a `TranscriptEvent` without touching `finalize` and are therefore
/// never counted as leaks, while post-STT discards (`Empty`,
/// `HallucinationFiltered` in v1.0) still count — the expensive Stage-3 work
/// ran either way.
struct Stage3CountingStt {
    inner: Arc<DeterministicLocalSttEngine>,
    /// Utterance ids whose `finalize()` was invoked (Stage-3 reaches).
    reached: Mutex<HashSet<String>>,
}

impl Stage3CountingStt {
    fn new(inner: Arc<DeterministicLocalSttEngine>) -> Self {
        Self {
            inner,
            reached: Mutex::new(HashSet::new()),
        }
    }

    /// `true` when this utterance's audio reached Stage-3 full STT.
    fn reached_stage3(&self, utterance_id: &UtteranceId) -> bool {
        self.reached
            .lock()
            .expect("stage3 lock poisoned")
            .contains(utterance_id.as_str())
    }

    /// Total Stage-3 full-STT reaches recorded so far.
    #[cfg(test)]
    fn stage3_reach_count(&self) -> usize {
        self.reached.lock().expect("stage3 lock poisoned").len()
    }

    /// Script the deterministic replay profile (delegates to the inner
    /// engine; scripting is not a Stage-3 reach).
    fn set_utterance_script(&self, utterance_id: &UtteranceId, transcript: impl Into<String>) {
        self.inner.set_utterance_script(utterance_id, transcript);
    }
}

#[async_trait]
impl SttEngine for Stage3CountingStt {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn supports_streaming(&self) -> bool {
        self.inner.supports_streaming()
    }

    async fn feed_frame(
        &self,
        utterance_id: &UtteranceId,
        pcm_16k: &[f32],
    ) -> Result<Option<String>> {
        // Streaming partials are not Stage-3 full transcription.
        self.inner.feed_frame(utterance_id, pcm_16k).await
    }

    async fn finalize(
        &self,
        utterance_id: &UtteranceId,
        full_pcm_16k: &[f32],
        hint_vocab: &[String],
    ) -> Result<RawSttOutput> {
        // Record the reach BEFORE delegating so the count can only ever
        // over-report an attempted transcription, never under-report one.
        self.reached
            .lock()
            .expect("stage3 lock poisoned")
            .insert(utterance_id.as_str().to_string());
        self.inner
            .finalize(utterance_id, full_pcm_16k, hint_vocab)
            .await
    }
}

/// Process-CPU (user+sys) in microseconds via `getrusage(RUSAGE_SELF)`.
pub fn process_cpu_us() -> u64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if rc != 0 {
        return 0;
    }
    let u = unsafe { usage.assume_init() };
    let user = u.ru_utime.tv_sec as u64 * 1_000_000 + u.ru_utime.tv_usec as u64;
    let sys = u.ru_stime.tv_sec as u64 * 1_000_000 + u.ru_stime.tv_usec as u64;
    user + sys
}

/// Best-effort resident memory in MiB (hardware profiles only).
pub fn process_rss_mb() -> Option<f64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    let u = unsafe { usage.assume_init() };
    if cfg!(target_os = "macos") {
        Some((u.ru_maxrss as f64) / 1_048_576.0)
    } else {
        Some((u.ru_maxrss as f64) / 1_024.0)
    }
}

#[derive(Clone, Debug, Default)]
pub struct SilenceMeasurement {
    pub cpu_us_per_sec: f64,
    pub wakeups_per_min: f64,
    pub events_during_silence: u64,
    pub seconds: f64,
    /// Harness corpus WAV decodes that ran INSIDE the measured CPU window.
    /// Must be `0`: decode is scaffolding excluded from the window
    /// (`SPEC-12` §3 fix; see [`preload_stream_audio`]).
    pub decodes_during_window: u64,
}

#[derive(Clone, Debug)]
pub struct UtteranceOutcome {
    pub script_index: Option<usize>,
    pub utterance_id: String,
    /// `final` | `discarded` | `no_segment`
    pub outcome: String,
    pub discard_reason: Option<String>,
    pub final_text: String,
    pub quarantined: bool,
    pub redacted: bool,
    pub redaction_kinds: Vec<String>,
    pub gt: Option<String>,
    pub first_word: Option<String>,
    pub expected_addressing: Option<String>,
    pub actual_addressing: Option<String>,
    pub addressing_score: Option<f32>,
    pub expected_skill: Option<String>,
    pub matched_skill: Option<String>,
    pub expected_redacted: Option<bool>,
    /// Actions/prompts fired while this utterance was ingested.
    pub actions_fired: u64,
    /// Streaming partials in emission order: (confirmed_prefix, text).
    pub partials: Vec<(String, String)>,
}

/// Per-stream-unit pipeline evidence.
#[derive(Clone, Debug)]
pub struct UnitOutcome {
    /// Corpus-relative unit path.
    pub unit: String,
    /// VAD segments completed in `mimir-audio` (pre-gate: upstream of the
    /// W1 earshot cascade and the W2 spoken-language gate).
    pub segments: usize,
    /// Segments whose audio reached Stage-3 full STT (post-gate
    /// `SttEngine::finalize` invocations). This is the counter
    /// `noise_stt_leak_rate` is defined over (`SPEC-12` §3).
    pub stage3_stt_reaches: usize,
}

#[derive(Clone, Debug)]
pub struct ScenarioOutcome {
    pub id: String,
    pub kind: String,
    /// Declared `ContextMode` (`SoloAmbient` / `InMeetingMuted` / ...).
    pub context_mode: String,
    /// Per-stream-unit evidence (segments vs Stage-3 STT reaches).
    pub units: Vec<UnitOutcome>,
    pub utterances: Vec<UtteranceOutcome>,
    /// Scenario scripts that never matched a captured segment.
    pub unmatched_scripts: Vec<usize>,
    /// Captured segments that had no scripted hypothesis.
    pub unscripted_segments: usize,
    pub total_segments: usize,
    /// Collected entity-bearing texts (notes, reel, cards) for context recall.
    pub context_texts: Vec<String>,
    pub silence: Option<SilenceMeasurement>,
}

/// Bus evidence collector (synchronous drain; no awaits inside).
struct Collector {
    rx: tokio::sync::broadcast::Receiver<MimirEvent>,
    started: VecDeque<UtteranceId>,
    partials: BTreeMap<String, Vec<(String, String)>>,
    context_texts: Vec<String>,
    /// Total bus events observed (steady-silence wakeup accounting).
    events: u64,
    /// ActionExecuted events carrying an Executed/AwaitingUserPrompt outcome.
    action_events: u64,
}

impl Collector {
    fn drain(&mut self, pipe: &mut SpeechSegmentPipeline) {
        while let Ok(ev) = self.rx.try_recv() {
            self.events += 1;
            match ev {
                MimirEvent::Audio(AudioEvent::SpeechStarted { utterance_id, .. }) => {
                    self.started.push_back(utterance_id);
                }
                MimirEvent::Transcript(TranscriptEvent::Partial {
                    utterance_id,
                    text,
                    confirmed_prefix,
                    ..
                }) => {
                    self.partials
                        .entry(utterance_id.as_str().to_string())
                        .or_default()
                        .push((
                            confirmed_prefix.as_str().to_string(),
                            text.as_str().to_string(),
                        ));
                }
                MimirEvent::Guard(GuardEvent::ScrubUtteranceAudio { ref utterance_id }) => {
                    let _ = pipe.scrub_utterance_audio(utterance_id);
                }
                MimirEvent::Skill(SkillEvent::SkillCompleted { summary, .. }) => {
                    self.context_texts.push(summary);
                }
                MimirEvent::Brain(BrainEvent::InterpretationNote {
                    summary,
                    extracted_entities,
                    ..
                }) => {
                    self.context_texts.push(summary);
                    self.context_texts.extend(extracted_entities);
                }
                MimirEvent::Brain(BrainEvent::AdhdReelUpdated(reel)) => {
                    self.context_texts.push(reel.right_now);
                    self.context_texts.extend(reel.active_threads);
                }
                MimirEvent::Brain(BrainEvent::ContextItemsSurfaced { topic, items, .. }) => {
                    self.context_texts.push(topic);
                    self.context_texts
                        .extend(items.iter().map(|i| i.title.clone()));
                }
                MimirEvent::ActionExecuted {
                    outcome:
                        ActionOutcome::Executed { .. } | ActionOutcome::AwaitingUserPrompt { .. },
                    ..
                } => {
                    self.action_events += 1;
                }
                _ => {}
            }
        }
    }
}

struct ActiveUtt {
    id: UtteranceId,
    script_index: Option<usize>,
    partial_pos: usize,
    unit_idx: usize,
}

/// Scripting metadata carried from segment finalization into the brain
/// ingestion path.
struct FinalMeta {
    script_index: Option<usize>,
    partials: Vec<(String, String)>,
}

/// One scenario execution against a fully wired production pipeline.
struct ScenarioRun {
    pipe: SpeechSegmentPipeline,
    stt: SttCoordinator,
    stt_eng: Arc<Stage3CountingStt>,
    skill_reg: Arc<SkillRegistry>,
    ctx_engine: ContextEngine,
    brain: SlidingWindowBrain,
    collector: Collector,
    active: Option<ActiveUtt>,
    next_script_idx: usize,
    next_noise_idx: usize,
    unit_segments: Vec<UnitOutcome>,
    utterances: Vec<UtteranceOutcome>,
    total_segments: usize,
    unscripted_segments: usize,
    unmatched_scripts: Vec<usize>,
    clock_start_ms: i64,
}

impl ScenarioRun {
    /// Push one 16 kHz frame batch, mirroring production coordinator ordering:
    /// drain events, script newly started utterances, stream a partial for the
    /// active utterance, then finalize completed segments.
    async fn drive_frame(
        &mut self,
        frame: &[f32],
        now_ms: i64,
        scen: &ScenarioFile,
        unit_idx: usize,
    ) -> Result<()> {
        let completed = self.pipe.push_samples(frame, now_ms)?;
        self.collector.drain(&mut self.pipe);

        // Script any utterance that started inside this push.
        while self.active.is_none() && self.pipe.is_speech_active() {
            let Some(uid) = self.collector.started.pop_front() else {
                break;
            };
            let unit = unit_idx;
            if self.next_script_idx < scen.utterance.len() {
                let idx = self.next_script_idx;
                self.next_script_idx += 1;
                let script = &scen.utterance[idx];
                let initial = script
                    .partials
                    .first()
                    .cloned()
                    .or_else(|| script.final_hyp.clone())
                    .unwrap_or_default();
                self.stt_eng.set_utterance_script(&uid, initial);
                self.active = Some(ActiveUtt {
                    id: uid,
                    script_index: Some(idx),
                    partial_pos: 0,
                    unit_idx: unit,
                });
            } else if !scen.segment_hyps.is_empty() {
                let hyp = scen.segment_hyps[self.next_noise_idx % scen.segment_hyps.len()].clone();
                self.next_noise_idx += 1;
                self.stt_eng.set_utterance_script(&uid, hyp);
                self.active = Some(ActiveUtt {
                    id: uid,
                    script_index: None,
                    partial_pos: 0,
                    unit_idx: unit,
                });
            } else {
                self.active = Some(ActiveUtt {
                    id: uid,
                    script_index: None,
                    partial_pos: 0,
                    unit_idx: unit,
                });
            }
        }

        // Streaming partial for the open utterance.
        if let Some(a) = self.active.as_ref() {
            if stt_frame(&self.stt, &a.id, frame, now_ms).await?.is_some() {
                self.collector.drain(&mut self.pipe);
                // Advance the scripted preview after each emitted partial.
                if let Some(idx) = a.script_index {
                    let script = &scen.utterance[idx];
                    if script.partials.len() > 1 {
                        let a = self.active.as_mut().expect("active");
                        a.partial_pos = (a.partial_pos + 1).min(script.partials.len() - 1);
                        let text = script.partials[a.partial_pos].clone();
                        let uid = a.id.clone();
                        self.stt_eng.set_utterance_script(&uid, text);
                    }
                }
            }
        }

        for seg in &completed {
            self.finalize_segment(seg, now_ms, scen, unit_idx).await?;
        }
        Ok(())
    }

    /// Finalize one completed VAD segment through STT -> guard -> classify ->
    /// brain, recording the per-utterance outcome.
    async fn finalize_segment(
        &mut self,
        seg: &CompletedSegment,
        now_ms: i64,
        scen: &ScenarioFile,
        fallback_unit_idx: usize,
    ) -> Result<()> {
        let (script_index, unit_idx) = match &self.active {
            Some(a) if a.id == seg.utterance_id => (a.script_index, a.unit_idx),
            _ => (None, fallback_unit_idx),
        };
        let was_unscripted = script_index.is_none() && scen.segment_hyps.is_empty();
        if was_unscripted {
            self.unscripted_segments += 1;
        }
        self.active = None;
        self.total_segments += 1;
        self.unit_segments[unit_idx].segments += 1;

        // Onset check: if the captured segment started after the scripted
        // speech onset, the profile "did not hear" the first word.
        if let Some(idx) = script_index {
            let script = &scen.utterance[idx];
            let clipped = script
                .onset_at_ms
                .map(|onset| seg.started_at_ms - self.clock_start_ms > onset as i64)
                .unwrap_or(false);
            let final_script = if clipped {
                script
                    .hyp_onset_clipped
                    .clone()
                    .or_else(|| script.final_hyp.clone())
            } else {
                script.final_hyp.clone()
            }
            .unwrap_or_default();
            self.stt_eng
                .set_utterance_script(&seg.utterance_id, final_script);
        }

        let partials = self
            .collector
            .partials
            .remove(seg.utterance_id.as_str())
            .unwrap_or_default();

        let evt = self
            .stt
            .on_speech_ended(
                &seg.utterance_id,
                &seg.pcm_16k,
                seg.started_at_ms,
                seg.ended_at_ms,
                seg.audio_path.clone(),
            )
            .await?;

        // Stage-3 reach accounting (`SPEC-12` §3): count this unit only when
        // its audio actually reached full STT — post-gate, at the
        // `SttEngine::finalize` boundary — never for pre-gate VAD segment
        // completions the W1/W2 gates discarded upstream. Post-STT discards
        // (`Empty`, v1.0 `HallucinationFiltered`) still count: the expensive
        // Stage-3 transcription ran either way.
        if self.stt_eng.reached_stage3(&seg.utterance_id) {
            self.unit_segments[unit_idx].stage3_stt_reaches += 1;
        }

        match evt {
            TranscriptEvent::Final {
                utterance_id,
                text,
                quarantined_secret,
                ..
            } => {
                self.process_final(
                    utterance_id,
                    text,
                    quarantined_secret,
                    FinalMeta {
                        script_index,
                        partials,
                    },
                    now_ms,
                    scen,
                )
                .await?;
            }
            TranscriptEvent::Discarded { reason, .. } => {
                self.collector.drain(&mut self.pipe);
                let script: Option<&UtteranceScript> =
                    script_index.and_then(|i| scen.utterance.get(i));
                self.utterances.push(UtteranceOutcome {
                    script_index,
                    utterance_id: seg.utterance_id.as_str().to_string(),
                    outcome: "discarded".to_string(),
                    discard_reason: Some(format!("{reason:?}")),
                    final_text: String::new(),
                    quarantined: false,
                    redacted: false,
                    redaction_kinds: Vec::new(),
                    gt: script.and_then(|s| s.gt.clone()),
                    first_word: script.and_then(|s| s.first_word.clone()),
                    expected_addressing: script.and_then(|s| s.expect_addressing.clone()),
                    actual_addressing: None,
                    addressing_score: None,
                    expected_skill: script.and_then(|s| s.expect_skill.clone()),
                    matched_skill: None,
                    expected_redacted: script.and_then(|s| s.expect_redacted),
                    actions_fired: 0,
                    partials,
                });
            }
            _ => {}
        }
        Ok(())
    }

    /// Mirror the `mimir-app` coordinator handling of a Final transcript:
    /// classify addressing, ingest into the sliding-window brain (which routes
    /// direct requests to skills), and record the outcome.
    async fn process_final(
        &mut self,
        utterance_id: UtteranceId,
        text: GuardedText,
        quarantined_secret: bool,
        meta: FinalMeta,
        now_ms: i64,
        scen: &ScenarioFile,
    ) -> Result<()> {
        let catalog = self.skill_reg.compact_catalog();
        let dec = self
            .ctx_engine
            .classify_utterance(&utterance_id, &text, &catalog);
        let conf_pct = (dec.score * 100.0).round() as u8;
        let ctx_snap = self.ctx_engine.snapshot();
        let actions_before = self.collector.action_events;

        let _ = self
            .brain
            .ingest_utterance(
                utterance_id.clone(),
                text.clone(),
                quarantined_secret,
                dec.classification,
                conf_pct,
                &ctx_snap,
                &catalog,
                now_ms,
            )
            .await;
        if scen.scenario.flush_per_utterance {
            let _ = self
                .brain
                .flush_ambient_batch(&ctx_snap, &catalog, now_ms, true)
                .await;
        }
        self.collector.drain(&mut self.pipe);
        let actions_fired = self.collector.action_events - actions_before;

        let script: Option<&UtteranceScript> =
            meta.script_index.and_then(|i| scen.utterance.get(i));
        self.utterances.push(UtteranceOutcome {
            script_index: meta.script_index,
            utterance_id: utterance_id.as_str().to_string(),
            outcome: "final".to_string(),
            discard_reason: None,
            final_text: text.as_str().to_string(),
            quarantined: quarantined_secret,
            redacted: text.has_redactions(),
            redaction_kinds: text.redactions().iter().map(|k| format!("{k:?}")).collect(),
            gt: script.and_then(|s| s.gt.clone()),
            first_word: script.and_then(|s| s.first_word.clone()),
            expected_addressing: script.and_then(|s| s.expect_addressing.clone()),
            actual_addressing: Some(format!("{:?}", dec.classification)),
            addressing_score: Some(dec.score),
            expected_skill: script.and_then(|s| s.expect_skill.clone()),
            matched_skill: dec.matched_skill_id.clone(),
            expected_redacted: script.and_then(|s| s.expect_redacted),
            actions_fired,
            partials: meta.partials,
        });
        Ok(())
    }
}

/// One streaming partial frame through the coordinator (returns the event).
async fn stt_frame(
    stt: &SttCoordinator,
    uid: &UtteranceId,
    frame: &[f32],
    now_ms: i64,
) -> Result<Option<TranscriptEvent>> {
    stt.on_audio_frame(uid, frame, now_ms).await
}

pub async fn run_scenario(
    scen: &ScenarioFile,
    corpus: &Corpus,
    root: &Path,
) -> Result<ScenarioOutcome> {
    let tmp = tempfile::tempdir()?;
    let store = MimirStore::open_in_memory()?;
    let bus = EventBus::new(4096);
    // Headless-daemon condition: telemetry suppressed unless a UI is attached.
    bus.set_ui_visible(false);
    let guard = Arc::new(SpeechGuard::default());

    let pipe = SpeechSegmentPipeline::new(
        AudioConfig::default(),
        Some(tmp.path().to_path_buf()),
        Box::new(EnergySpectralVad::default()),
        store.clone(),
        bus.clone(),
    );

    let stt_eng = Arc::new(Stage3CountingStt::new(Arc::new(
        DeterministicLocalSttEngine::new("deterministic-replay"),
    )));
    let stt = SttCoordinator::new(
        stt_eng.clone(),
        guard.clone(),
        store.clone(),
        bus.clone(),
        vec!["Mimir".to_string()],
    );

    let gws: Arc<dyn ContextConnector> = Arc::new(GoogleWorkspaceCrateConnector::new(
        tmp.path().to_path_buf(),
        BTreeMap::new(),
        None,
        Arc::new(EvalGwsMock),
        guard.clone(),
    ));
    let connectors = vec![gws];

    let skill_reg = Arc::new(SkillRegistry::new());
    skill_reg.load_skills_dir(&root.join("skills"), false)?;

    let exec = Arc::new(RecordingActionExecutor::default());
    let gate = Arc::new(PolicyGate::new(
        ActionsConfig::default(),
        exec.clone(),
        store.clone(),
        bus.clone(),
    ));
    let skill_runner = Arc::new(SkillRunner::new(
        skill_reg.clone(),
        gate.clone(),
        connectors.clone(),
        guard.clone(),
        bus.clone(),
    ));
    // Deterministic slmrs resolution: never scan PATH.
    skill_runner.set_slmrs_binary_override(Some(PathBuf::from("/nonexistent/slmrs")));

    let ctx_engine = ContextEngine::new(Vec::new(), bus.clone());
    match scen.scenario.context_mode.as_str() {
        "InMeetingMuted" => {
            ctx_engine.inject_signal(
                &[PartialContextSignal {
                    source_id: "eval-meet-extension".to_string(),
                    in_call: Some(true),
                    platform: Some(MeetingPlatform::GoogleMeet),
                    mute_state: Some(MuteState::Muted),
                    mute_confidence: Some(SignalConfidence::High),
                    ..Default::default()
                }],
                1_000,
            );
        }
        "InMeetingUnmuted" => {
            ctx_engine.inject_signal(
                &[PartialContextSignal {
                    source_id: "eval-meet-extension".to_string(),
                    in_call: Some(true),
                    platform: Some(MeetingPlatform::GoogleMeet),
                    mute_state: Some(MuteState::Unmuted),
                    mute_confidence: Some(SignalConfidence::High),
                    ..Default::default()
                }],
                1_000,
            );
        }
        _ => {}
    }

    let router = Arc::new(LlmRouter::new(
        Arc::new(LocalHeuristicLlmProvider),
        Arc::new(LocalHeuristicLlmProvider),
    ));
    let brain = SlidingWindowBrain::new(
        BrainConfig::default(),
        router,
        skill_runner,
        connectors,
        guard.clone(),
        bus.clone(),
    );

    let mut run = ScenarioRun {
        pipe,
        stt,
        stt_eng,
        skill_reg,
        ctx_engine,
        brain,
        collector: Collector {
            rx: bus.subscribe(),
            started: VecDeque::new(),
            partials: BTreeMap::new(),
            context_texts: Vec::new(),
            events: 0,
            action_events: 0,
        },
        active: None,
        next_script_idx: 0,
        next_noise_idx: 0,
        unit_segments: Vec::new(),
        utterances: Vec::new(),
        total_segments: 0,
        unscripted_segments: 0,
        unmatched_scripts: Vec::new(),
        clock_start_ms: 60_000,
    };

    // FIX (`silence_cpu_us_per_sec` window): decode every corpus WAV BEFORE
    // the measured window opens. The harness's own `hound` decode is
    // measurement scaffolding, not product cost — running it inside the
    // window contributed ~535 of the measured ~569 us/s while the product's
    // real steady-silence cost is ~34 us/s with zero decoder calls across
    // 60 s of silence. The window below now covers only the product
    // pipeline: resampler -> VAD -> segmenter -> STT -> guard -> brain.
    let preloaded = preload_stream_audio(corpus, scen)?;

    let is_silence = scen.scenario.kind == ScenarioKind::Silence;
    let cpu_before = if is_silence { process_cpu_us() } else { 0 };
    let decodes_before = if is_silence { corpus_decode_count() } else { 0 };
    let mut audio_pos_ms: i64 = 0;

    // ------------------------------------------------------------ stream loop
    for (unit_idx, unit) in scen.stream.iter().enumerate() {
        let decoded = &preloaded[unit_idx];
        let rate = decoded.sample_rate;
        let samples = &decoded.samples;
        let mut resampler = StreamingResampler::new(rate)?;
        run.unit_segments.push(UnitOutcome {
            unit: unit.unit.clone(),
            segments: 0,
            stage3_stt_reaches: 0,
        });
        let unit_start_ms = audio_pos_ms;
        let rate_i = rate as i64;

        let mut out16: Vec<f32> = Vec::with_capacity(4096);
        let mut fed: usize = 0;
        for chunk in samples.chunks(1024) {
            fed += chunk.len();
            resampler.process_into(chunk, &mut out16)?;
            let now = run.clock_start_ms + unit_start_ms + ((fed as i64) * 1_000) / rate_i;
            // Push in production-sized 512-sample frames (32 ms).
            for frame in out16.chunks(512) {
                run.drive_frame(frame, now, scen, unit_idx).await?;
            }
            out16.clear();
        }
        audio_pos_ms = unit_start_ms + ((samples.len() as i64) * 1_000) / rate_i;

        // Post-unit digital-silence gap at 16 kHz.
        let gap_ms = unit.gap_ms.unwrap_or(scen.scenario.carrier_gap_ms);
        let gap_samples = ((gap_ms as usize) * 16_000) / 1_000;
        let gap_start = audio_pos_ms;
        let mut fed_gap: usize = 0;
        let silence_chunk: Vec<f32> = vec![0.0; 512];
        while fed_gap < gap_samples {
            let take = (gap_samples - fed_gap).min(512);
            fed_gap += take;
            let now = run.clock_start_ms + gap_start + ((fed_gap as i64) * 1_000) / 16_000;
            run.drive_frame(&silence_chunk[..take], now, scen, unit_idx)
                .await?;
        }
        audio_pos_ms = gap_start + ((gap_samples as i64) * 1_000) / 16_000;
    }

    // Silence accounting snapshot taken before teardown work.
    let cpu_after = if is_silence { process_cpu_us() } else { 0 };
    let decodes_after = if is_silence { corpus_decode_count() } else { 0 };
    let silence_events = run.collector.events;
    let silence_seconds = audio_pos_ms as f64 / 1_000.0;

    // Flush any still-open segment at stream end.
    let now_end = run.clock_start_ms + audio_pos_ms;
    if let Some(seg) = run.pipe.flush(now_end)? {
        run.finalize_segment(
            &seg,
            now_end,
            scen,
            run.unit_segments.len().saturating_sub(1),
        )
        .await?;
    }

    // Post-stream brain flush (ambient batch + reel), mirroring idle expiry.
    {
        let catalog = run.skill_reg.compact_catalog();
        let ctx_snap = run.ctx_engine.snapshot();
        let _ = run
            .brain
            .flush_ambient_batch(&ctx_snap, &catalog, now_end, true)
            .await;
        run.collector.drain(&mut run.pipe);
    }

    let silence = if is_silence {
        let cpu_us = cpu_after.saturating_sub(cpu_before) as f64;
        Some(SilenceMeasurement {
            cpu_us_per_sec: if silence_seconds > 0.0 {
                cpu_us / silence_seconds
            } else {
                0.0
            },
            wakeups_per_min: if silence_seconds > 0.0 {
                silence_events as f64 * 60.0 / silence_seconds
            } else {
                0.0
            },
            events_during_silence: silence_events,
            seconds: silence_seconds,
            decodes_during_window: decodes_after.saturating_sub(decodes_before),
        })
    } else {
        None
    };

    // Fold unmatched scripts into explicit `no_segment` outcomes.
    for (idx, script) in scen.utterance.iter().enumerate() {
        if !run.utterances.iter().any(|u| u.script_index == Some(idx)) {
            run.unmatched_scripts.push(idx);
            run.utterances.push(UtteranceOutcome {
                script_index: Some(idx),
                utterance_id: String::new(),
                outcome: "no_segment".to_string(),
                discard_reason: None,
                final_text: String::new(),
                quarantined: false,
                redacted: false,
                redaction_kinds: Vec::new(),
                gt: script.gt.clone(),
                first_word: script.first_word.clone(),
                expected_addressing: script.expect_addressing.clone(),
                actual_addressing: None,
                addressing_score: None,
                expected_skill: script.expect_skill.clone(),
                matched_skill: None,
                expected_redacted: script.expect_redacted,
                actions_fired: 0,
                partials: Vec::new(),
            });
        }
    }

    Ok(ScenarioOutcome {
        id: scen.scenario.id.clone(),
        kind: scen.scenario.kind.as_str().to_string(),
        context_mode: scen.scenario.context_mode.clone(),
        units: run.unit_segments,
        utterances: run.utterances,
        unmatched_scripts: run.unmatched_scripts,
        unscripted_segments: run.unscripted_segments,
        total_segments: run.total_segments,
        context_texts: run.collector.context_texts,
        silence,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mimir_core::DiscardReason;
    use sha2::{Digest, Sha256};

    /// Deterministic LCG noise, matching the corpus room-tone generator.
    fn lcg_noise(seed: u32, n: usize) -> Vec<f32> {
        let mut state = seed & 0x7FFF_FFFF;
        (0..n)
            .map(|_| {
                state = (state.wrapping_mul(1_103_515_245).wrapping_add(12_345)) & 0x7FFF_FFFF;
                ((state >> 8) & 0xFFFF) as f32 / 32768.0 - 1.0
            })
            .collect()
    }

    /// Room tone at ~-58 dBFS RMS (the pinned silence asset's profile).
    fn room_tone_dbfs58(n: usize) -> Vec<f32> {
        let target_rms = 10f32.powf(-58.0 / 20.0);
        lcg_noise(2026, n)
            .into_iter()
            .map(|u| u * target_rms / (1.0 / 3f32.sqrt()))
            .collect()
    }

    fn write_wav_16bit(path: &Path, rate: u32, samples: &[f32]) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).expect("create wav");
        for &s in samples {
            let v = (s * 32_767.0) as i16;
            writer.write_sample(v).expect("write sample");
        }
        writer.finalize().expect("finalize wav");
    }

    /// Build a verified single-file corpus in a tempdir.
    fn synth_corpus(rel: &str, rate: u32, samples: &[f32]) -> (tempfile::TempDir, Corpus) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        write_wav_16bit(&path, rate, samples);
        let bytes = std::fs::read(&path).expect("read wav");
        let digest = hex::encode(Sha256::digest(&bytes));
        let index = serde_json::json!({
            "corpus_id": "mimir-eval-corpus-synth",
            "schema_version": 1,
            "downloaded_bytes": bytes.len(),
            "files": {
                rel: {
                    "sha256": digest,
                    "origin": "derived",
                    "category": "derived",
                }
            }
        });
        std::fs::write(
            tmp.path().join("_corpus_index.json"),
            serde_json::to_string_pretty(&index).expect("serialize index"),
        )
        .expect("write index");
        let corpus = Corpus::open_verify(tmp.path()).expect("verify corpus");
        (tmp, corpus)
    }

    fn scenario(toml_src: &str) -> ScenarioFile {
        toml::from_str(toml_src).expect("parse scenario")
    }

    /// FIX 2 (window exclusion, unit level): the Stage-3 counter must mark
    /// exactly the `finalize()` (full-transcription) invocations — never
    /// streaming partials, never sub-300 ms segments the coordinator
    /// discards as `TooShort` upstream of the engine.
    #[tokio::test]
    async fn stage3_counter_marks_finalize_reaches_only() {
        let store = MimirStore::open_in_memory().expect("store");
        let bus = EventBus::new(4096);
        bus.set_ui_visible(false);
        let guard = Arc::new(SpeechGuard::default());
        let engine = Arc::new(Stage3CountingStt::new(Arc::new(
            DeterministicLocalSttEngine::new("deterministic-replay"),
        )));
        let stt = SttCoordinator::new(
            engine.clone(),
            guard,
            store,
            bus,
            vec!["Mimir".to_string()],
        );

        let uid = UtteranceId::new();
        engine.set_utterance_script(&uid, "hello world");

        // Streaming partials are not Stage-3 reaches.
        let loud: Vec<f32> = (0..512)
            .map(|i| ((i as f32) * 0.05).sin() * 0.2)
            .collect();
        let _ = stt.on_audio_frame(&uid, &loud, 1_000).await.expect("frame");
        assert_eq!(engine.stage3_reach_count(), 0);
        assert!(!engine.reached_stage3(&uid));

        // A sub-300 ms segment is discarded pre-STT: no Stage-3 reach.
        let short: Vec<f32> = vec![0.2; 4_000]; // 250 ms at 16 kHz
        match stt
            .on_speech_ended(&uid, &short, 0, 250, None)
            .await
            .expect("short segment")
        {
            TranscriptEvent::Discarded {
                reason: DiscardReason::TooShort,
                ..
            } => {}
            other => panic!("expected TooShort, got {other:?}"),
        }
        assert!(!engine.reached_stage3(&uid));
        assert_eq!(engine.stage3_reach_count(), 0);

        // A full segment reaches Stage 3 exactly once and finalizes.
        let full: Vec<f32> = vec![0.2; 16_000]; // 1 s at 16 kHz
        match stt
            .on_speech_ended(&uid, &full, 0, 1_000, None)
            .await
            .expect("full segment")
        {
            TranscriptEvent::Final { text, .. } => assert_eq!(text.as_str(), "hello world"),
            other => panic!("expected Final, got {other:?}"),
        }
        assert!(engine.reached_stage3(&uid));
        assert_eq!(engine.stage3_reach_count(), 1);
    }

    /// FIX 1 (window exclusion): the harness's own corpus decode (`hound`)
    /// must run BEFORE the silence-CPU measurement window opens. The window
    /// snapshots the process-wide decode counter at open and close, so the
    /// exclusion is asserted deterministically — independent of machine
    /// speed, CPU-accounting granularity, and concurrent test load. (Before
    /// the fix, the per-unit decode ran inside the window and dominated the
    /// measurement: ~535 of the measured ~569 us/s.)
    #[tokio::test]
    async fn silence_cpu_window_excludes_corpus_decode() {
        let root = crate::find_repo_root().expect("repo root");
        // 12 s of 48 kHz room tone at ~-58 dBFS RMS, mirroring the pinned
        // `derived/silence_room_tone_60s_48k.wav` asset profile.
        let rate: u32 = 48_000;
        let secs = 12usize;
        let tone = room_tone_dbfs58(rate as usize * secs);

        let (tmp, corpus) = synth_corpus("derived/silence_room_tone_test.wav", rate, &tone);
        let scen = scenario(
            r#"
            [scenario]
            id = "silence_window_test"
            kind = "silence"
            description = "synthetic room tone for window-exclusion test"
            context_mode = "SoloAmbient"

            [[stream]]
            unit = "derived/silence_room_tone_test.wav"
            gap_ms = 0
            "#,
        );

        // Sanity: the harness decode path is exercised and counted.
        let decodes_before_run = corpus_decode_count();
        let outcome = run_scenario(&scen, &corpus, &root).await.expect("run");
        assert!(
            corpus_decode_count() > decodes_before_run,
            "the scenario's unit WAV must have been decoded exactly once by the harness"
        );

        let sil = outcome.silence.as_ref().expect("silence measurement");
        assert!((sil.seconds - secs as f64).abs() < 0.1);
        assert_eq!(sil.events_during_silence, 0);
        assert_eq!(sil.decodes_during_window, 0);
        assert_eq!(outcome.total_segments, 0);
        assert_eq!(outcome.units.len(), 1);
        assert_eq!(outcome.units[0].segments, 0);
        assert_eq!(outcome.units[0].stage3_stt_reaches, 0);
        // Product-only window: positive and finite.
        assert!(sil.cpu_us_per_sec.is_finite() && sil.cpu_us_per_sec >= 0.0);
        drop(tmp);
    }

    /// FIX 2 (attribution): Stage-3 reaches are attributed per stream unit
    /// through the full production pipeline. A loud 220 Hz tone is voiced to
    /// the `EnergySpectralVad`, so on the ungated v1.0 pipeline every
    /// completed segment also reaches Stage-3 full STT; the per-unit counters
    /// must agree. (Once the W2 spoken-language gate merges, the same clip's
    /// segments are discarded pre-STT and its `stage3_stt_reaches` drops to
    /// zero — the runner-level definition test covers that side.)
    #[tokio::test]
    async fn stage3_reaches_are_attributed_per_stream_unit() {
        let root = crate::find_repo_root().expect("repo root");
        let rate: u32 = 16_000;
        let burst: Vec<f32> = (0..rate)
            .map(|i| {
                ((i as f32) * 2.0 * std::f32::consts::PI * 220.0 / rate as f32).sin() * 0.3
            })
            .collect();

        let (tmp, corpus) = synth_corpus("noise/sine_burst.wav", rate, &burst);
        let scen = scenario(
            r#"
            # Loud tonal burst: the v1.0 pipeline segments it and leaks it
            # into Stage 3 full STT (the classic pre-gate leak signal).
            segment_hyps = ["thank you"]

            [scenario]
            id = "noise_sine_burst"
            kind = "noise"
            description = "loud tonal burst leaked into Stage 3 STT"
            context_mode = "SoloAmbient"

            [[stream]]
            unit = "noise/sine_burst.wav"
            gap_ms = 800
            "#,
        );

        let outcome = run_scenario(&scen, &corpus, &root).await.expect("run");
        assert_eq!(outcome.units.len(), 1);
        let u = &outcome.units[0];
        assert!(u.segments >= 1, "the loud burst must complete a VAD segment");
        assert_eq!(
            u.stage3_stt_reaches, u.segments,
            "ungated v1.0 pipeline: every completed segment reaches Stage 3"
        );
        assert!(u.stage3_stt_reaches >= 1);
        assert!(
            outcome.utterances.iter().any(|utt| utt.outcome == "final"),
            "the scripted hypothesis must survive to a Final transcript"
        );
        drop(tmp);
    }
}
