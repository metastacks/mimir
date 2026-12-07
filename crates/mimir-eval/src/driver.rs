//! Scenario driver: wires the exact production crate pipeline and replays
//! corpus audio through it, mirroring the `mimir-app` coordinator flow
//! (`push_samples` -> segment completion -> `on_speech_ended` -> classify ->
//! brain ingest) with a deterministic scripted STT profile.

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
    MeetingPlatform, MimirEvent, MimirStore, MuteState, PartialContextSignal, SignalConfidence,
    SkillEvent, TranscriptEvent, UtteranceId,
};
use mimir_guard::SpeechGuard;
use mimir_skills::{SkillRegistry, SkillRunner};
use mimir_stt::{DeterministicLocalSttEngine, SttCoordinator};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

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

/// Raw corpus WAV at its native sample rate, mono f32 (the eval exercises the
/// production `StreamingResampler` itself rather than pre-resampling).
fn load_wav_native_rate(path: &Path) -> Result<(u32, Vec<f32>)> {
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

#[derive(Clone, Debug)]
pub struct ScenarioOutcome {
    pub id: String,
    pub kind: String,
    /// Declared `ContextMode` (`SoloAmbient` / `InMeetingMuted` / ...).
    pub context_mode: String,
    /// (unit rel path, completed segment count) per stream unit.
    pub units: Vec<(String, usize)>,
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
    stt_eng: Arc<DeterministicLocalSttEngine>,
    skill_reg: Arc<SkillRegistry>,
    ctx_engine: ContextEngine,
    brain: SlidingWindowBrain,
    collector: Collector,
    active: Option<ActiveUtt>,
    next_script_idx: usize,
    next_noise_idx: usize,
    unit_segments: Vec<(String, usize)>,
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
        self.unit_segments[unit_idx].1 += 1;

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

    let stt_eng = Arc::new(DeterministicLocalSttEngine::new("deterministic-replay"));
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

    let is_silence = scen.scenario.kind == ScenarioKind::Silence;
    let cpu_before = if is_silence { process_cpu_us() } else { 0 };
    let mut audio_pos_ms: i64 = 0;

    // ------------------------------------------------------------ stream loop
    for (unit_idx, unit) in scen.stream.iter().enumerate() {
        let path = corpus.unit_path(&unit.unit);
        let (rate, samples) = load_wav_native_rate(&path)
            .with_context(|| format!("loading corpus unit {}", unit.unit))?;
        let mut resampler = StreamingResampler::new(rate)?;
        run.unit_segments.push((unit.unit.clone(), 0));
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
