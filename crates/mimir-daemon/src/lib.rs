//! `mimir_daemon`: the library behind the headless `mimird` binary
//! (`SPEC-00` `REQ-IPC-01`, ADR-009, `AC-059`).
//!
//! `mimird` is the always-on, zero-AppKit / zero-WebKit background service of
//! the `v1.1` split runtime. It owns the entire production pipeline —
//! connectors, skills, sliding-window brain, STT, and the 4-stage low-power
//! audio cascade — and serves `UiSnapshot` / `MimirEvent` / `UiCommand`
//! frames to ephemeral tray/HUD/CLI clients over a `0600` owner-only Unix
//! domain socket via [`mimir_ipc::IpcDaemonHost`].
//!
//! This crate MUST NOT depend on `mimir-ui` / `dioxus` / `WebKit` (enforced
//! by `mimir-harness` Gate 2): closing the HUD tears down the whole WebKit
//! helper tree while `mimird` keeps capturing audio without dropping a frame.
//!
//! v1.1 wiring highlights:
//!
//! - **Stage-0/1/2/3 audio cascade** (`SPEC-01`, `AC-052`/`AC-053`): the
//!   capture worker parks on the [`mimir_audio::AudioWakeNotify`] edge while
//!   the `earshot` micro-VAD cascade is asleep, with the pre-resampler
//!   noise-floor gate and 3 s raw pre-roll living inside
//!   [`mimir_audio::StreamingResampler`]; Stage-2 spoken-language gating and
//!   Stage-3 full STT run inside [`mimir_stt::SttCoordinator`].
//! - **Zero-poll platform events** (`SPEC-07` `REQ-PLT-01`, `AC-058`): the
//!   v1.0 2-second hardware/power polling ticker is replaced by the
//!   interrupt-driven [`mimir_platform::PlatformEventStream`] (CoreAudio
//!   property listeners + IOKit sleep/wake callbacks on macOS;
//!   channel-driven elsewhere).
//! - **IPC daemon host** (`SPEC-00` `REQ-IPC-01`, `AC-056`): live
//!   `UiSnapshot` hydration, `client_count > 0` telemetry gating, and
//!   `UiCommand` forwarding back onto the daemon [`mimir_core::EventBus`].
//! - **E-core QoS** (`REQ-PLT-02`): the daemon pins itself to Apple Silicon
//!   efficiency cores via `pthread_set_qos_class_self_np(QOS_CLASS_UTILITY)`.

use anyhow::Result;
use mimir_actions::PolicyGate;
use mimir_audio::{
    list_hardware_input_devices, start_lock_free_mic_stream, DeviceSelector, EnergySpectralVad,
    LiveMicCaptureHandle, SpeechSegmentPipeline, StreamingResampler,
};
use mimir_brain::{
    GeminiLlmProvider, LlmRouter, LocalHeuristicLlmProvider, OllamaEmbeddingProvider,
    OllamaLlmProvider, SlidingWindowBrain,
};
use mimir_connectors::{
    load_plugin_descriptors_dir, CliStructuredConnector, GoogleWorkspaceCrateConnector,
    LiveGwsHttpTransport, McpStreamableHttpConnector, ObsidianVaultConnector,
};
use mimir_context::ContextEngine;
use mimir_core::{
    ActionOrigin, ActionRequest, AudioEvent, BrainEvent, ContextConnector, ContextProbe, EventBus,
    EventId, GuardEvent, MimirConfig, MimirEvent, MimirStore, OpenTarget, SttEngine,
    TranscriptEvent, UiCommand, UtteranceId,
};
use mimir_guard::SpeechGuard;
use mimir_ipc::IpcDaemonHost;
use mimir_platform::{
    apply_daemon_efficiency_core_qos, DesktopActionExecutor, GoogleMeetCompanionProbe,
    MeetExtensionPayload, PlatformEventStream, PowerLifecycleEvent, SystemMonitorEvent,
};
use mimir_skills::{SkillRegistry, SkillRunner};
use mimir_stt::whisper_local::WhisperLocalSttEngine;
use mimir_stt::{
    ensure_default_whisper_model, DeterministicLocalSttEngine, SttCoordinator,
    DEFAULT_WHISPER_MODEL_FILENAME,
};
use ringbuf::{traits::Consumer, HeapCons};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Idle audio-consumer quantum while the Stage-1 cascade is asleep
/// (`SPEC-00` §5.2): the widened CoreAudio DMA buffer equivalent
/// (`2048`–`4096` frames ≈ `85`–`170 ms`). The consumer parks on the
/// [`mimir_audio::AudioWakeNotify`] edge for this long before re-checking the
/// capture ring, so steady silence costs one bounded timeout wakeup per
/// quantum instead of the v1.0 fixed `64 ms` poll — and a voice onset fires
/// the notify edge immediately.
pub const IDLE_WAKE_QUANTUM_MS: u64 = 170;

/// Interactive audio-consumer cadence while the cascade is awake, an utterance
/// is active, or a client has the HUD open (v1.0 parity).
pub const INTERACTIVE_CADENCE_MS: u64 = 32;

/// Consolidated product tick (context refresh, brain quiet-batch settling,
/// idle Metal STT unload). Only product work runs here — the v1.0
/// hardware/power polling that used to share this cadence moved to the
/// interrupt-driven [`PlatformEventStream`] (`REQ-PLT-01`).
pub const PRODUCT_TICK_SECS: u64 = 2;

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Cross-task signal from the zero-poll [`PlatformEventStream`] to the audio
/// capture worker: bumping `generation` requests a microphone re-reconcile,
/// and `force_restart` marks a sleep/wake transition where the `cpal` stream
/// must be rebuilt even though the input device list is unchanged
/// (`SPEC-07`, `REQ-UI-07`).
#[derive(Default)]
struct AudioReattachSignal {
    generation: AtomicU64,
    force_restart: AtomicBool,
}

impl AudioReattachSignal {
    /// Requests a microphone re-reconcile; `force_restart` also rebuilds the capture stream.
    fn request(&self, force_restart: bool) {
        if force_restart {
            self.force_restart.store(true, Ordering::Release);
        }
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Current request generation (incremented by every `request`).
    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Consumes the sticky force-restart flag set by a `SystemWoke` transition.
    fn take_force_restart(&self) -> bool {
        self.force_restart.swap(false, Ordering::AcqRel)
    }
}

/// v1.1 audio-consumer cadence decision (`SPEC-00` §5.2 item 1).
///
/// `ParkedOnWake` — the steady-silence state: the Stage-1 `earshot` cascade
/// is asleep, no client has the HUD open, and no utterance is being
/// accumulated, so the consumer parks on the `AudioWakeNotify` edge with the
/// bounded [`IDLE_WAKE_QUANTUM_MS`] quantum. `Interactive` keeps the v1.0
/// [`INTERACTIVE_CADENCE_MS`] poll while speech is live.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerCadence {
    /// Park on the Stage-1 `AudioWakeNotify` edge (bounded idle quantum).
    ParkedOnWake,
    /// Active speech / open HUD: poll at the interactive cadence.
    Interactive,
}

/// Pure cadence decision, extracted for unit testing.
pub fn audio_worker_cadence(
    stage1_awake: bool,
    ui_visible: bool,
    speech_active: bool,
) -> WorkerCadence {
    if stage1_awake || ui_visible || speech_active {
        WorkerCadence::Interactive
    } else {
        WorkerCadence::ParkedOnWake
    }
}

/// Options for [`run`].
#[derive(Default)]
pub struct DaemonOptions {
    /// Explicit socket path override (`--socket`); defaults to
    /// [`mimir_ipc::default_socket_path`] (honoring `$MIMIR_IPC_SOCK`).
    pub socket_path: Option<PathBuf>,
    /// Fast non-GUI startup check: build the daemon graph, log diagnostics,
    /// and exit without serving the socket or capturing audio.
    pub headless_check: bool,
}

/// Runs the headless `mimird` daemon until process exit (`AC-059`).
///
/// Returns only on fatal startup errors; steady-state shutdown happens via
/// `UiCommand::QuitApp` (forwarded from any attached client), which releases
/// the Metal STT residency sets, tears down the IPC socket, and exits `0`.
pub fn run(options: DaemonOptions) -> Result<()> {
    // Pin the daemon (and every thread it creates / lock it takes) to Apple
    // Silicon efficiency cores (`REQ-PLT-02`). No-op on non-Darwin platforms.
    apply_daemon_efficiency_core_qos();

    let data_dir = MimirConfig::default_data_dir();
    let models_dir = data_dir.join("models");
    let cfg_path = data_dir.join("config.toml");
    let cfg = MimirConfig::load_or_default(&cfg_path)?;
    let store = MimirStore::open(&data_dir.join("mimir.db"))?;
    let bus = EventBus::new(2048);
    let guard = Arc::new(SpeechGuard::new(cfg.guard.clone()));

    // Build read-only connectors: embedded `google-workspace` crate + Obsidian FTS5 + `plugins/*.toml`.
    let mut connectors: Vec<Arc<dyn ContextConnector>> = Vec::new();
    let gws_transport = Arc::new(LiveGwsHttpTransport::new());
    let gws_conn = Arc::new(GoogleWorkspaceCrateConnector::new(
        cfg.connectors.gws_default_config_dir.clone(),
        cfg.connectors.gws_profiles.clone(),
        Some(data_dir.join("discovery_cache")),
        gws_transport.clone(),
        guard.clone(),
    ));
    connectors.push(gws_conn.clone());

    let obs_conn = Arc::new(ObsidianVaultConnector::new(
        cfg.connectors.obsidian_vaults.clone(),
        store.clone(),
        guard.clone(),
    ));
    connectors.push(obs_conn.clone());

    let plugins_dir = cfg
        .connectors
        .plugins_dir
        .clone()
        .unwrap_or_else(|| resolve_bundled_dir("plugins"));
    if let Ok(descs) = load_plugin_descriptors_dir(&plugins_dir) {
        for desc in descs {
            match desc.plugin.transport.as_str() {
                "mcp" => {
                    if let Ok(c) = McpStreamableHttpConnector::from_descriptor(&desc, guard.clone())
                    {
                        connectors.push(Arc::new(c));
                    }
                }
                "cli_json" if desc.plugin.id != "obsidian" => {
                    if let Ok(c) = CliStructuredConnector::from_descriptor(desc, guard.clone()) {
                        connectors.push(Arc::new(c));
                    }
                }
                _ => {}
            }
        }
    }

    let skill_registry = Arc::new(SkillRegistry::new());
    let bundled_skills_dir = resolve_bundled_dir("skills");
    let _ = skill_registry.load_skills_dir(&bundled_skills_dir, false);
    for dir in &cfg.connectors.skills_dirs {
        let _ = skill_registry.load_skills_dir(dir, true);
    }

    if options.headless_check {
        let mics = list_hardware_input_devices();
        tracing::info!(
            "mimird headless check OK: {} audio inputs detected, {} skills registered, socket would be {}",
            mics.len(),
            skill_registry.compact_catalog().len(),
            options
                .socket_path
                .clone()
                .or_else(|| mimir_ipc::default_socket_path().ok())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<unresolvable>".to_string())
        );
        return Ok(());
    }

    let action_executor = Arc::new(DesktopActionExecutor);
    let policy_gate = Arc::new(PolicyGate::new(
        cfg.actions.clone(),
        action_executor,
        store.clone(),
        bus.clone(),
    ));
    let skill_runner = Arc::new(SkillRunner::new(
        skill_registry.clone(),
        policy_gate.clone(),
        connectors.clone(),
        guard.clone(),
        bus.clone(),
    ));

    let meet_probe = GoogleMeetCompanionProbe::new();
    let probes: Vec<Arc<dyn ContextProbe>> = vec![Arc::new(meet_probe.clone())];
    let context_engine = Arc::new(ContextEngine::new(probes, bus.clone()));

    let ollama_structured = Arc::new(
        OllamaLlmProvider::new(
            cfg.brain.ollama_endpoint.clone(),
            cfg.brain.ollama_model.clone(),
        )
        .with_json_schema(OllamaLlmProvider::ambient_state_json_schema()),
    );
    let fast_llm: Arc<dyn mimir_core::LlmProvider> = match cfg.brain.fast_provider.as_str() {
        "heuristic-local" => Arc::new(LocalHeuristicLlmProvider),
        "ollama" => ollama_structured.clone(),
        _ => Arc::new(GeminiLlmProvider::new(cfg.brain.gemini_fast_model.clone())),
    };
    let deep_llm: Arc<dyn mimir_core::LlmProvider> = match cfg.brain.deep_provider.as_str() {
        "heuristic-local" => Arc::new(LocalHeuristicLlmProvider),
        "ollama" => Arc::new(OllamaLlmProvider::new(
            cfg.brain.ollama_endpoint.clone(),
            cfg.brain.ollama_model.clone(),
        )),
        _ => Arc::new(GeminiLlmProvider::new(cfg.brain.gemini_deep_model.clone())),
    };
    // Automatic 3-tier failover: primary -> local Ollama SLM (when primary is cloud
    // and GEMINI_API_KEY is absent in LaunchServices/Keychain) -> LocalHeuristicLlmProvider.
    let secondary_fallback: Option<Arc<dyn mimir_core::LlmProvider>> =
        if cfg.brain.fast_provider != "heuristic-local" && cfg.brain.fast_provider != "ollama" {
            Some(ollama_structured)
        } else {
            None
        };
    let router = Arc::new(LlmRouter::with_fallbacks(
        fast_llm,
        deep_llm,
        secondary_fallback,
        Arc::new(LocalHeuristicLlmProvider),
    ));

    let embedder = Arc::new(OllamaEmbeddingProvider::new(
        cfg.brain.ollama_endpoint.clone(),
        cfg.brain.ollama_embedding_model.clone(),
    ));
    let brain = Arc::new(
        SlidingWindowBrain::new(
            cfg.brain.clone(),
            router,
            skill_runner,
            connectors,
            guard.clone(),
            bus.clone(),
        )
        .with_store(store.clone())
        .with_embedder(embedder)
        .with_background_prefetch(true),
    );

    // Register lazy Apple Metal Whisper model if cached (0 MB Metal VRAM & 0% GPU while idle;
    // loads on first speech in ~80 ms and unloads automatically after idle timeout).
    let cached_whisper_path = models_dir.join(DEFAULT_WHISPER_MODEL_FILENAME);
    let initial_stt_engine: Arc<dyn SttEngine> = if cached_whisper_path.is_file() {
        match WhisperLocalSttEngine::new_lazy(&cached_whisper_path) {
            Ok(eng) => {
                tracing::info!(
                    "Registered lazy Apple Metal STT model (0 MB idle VRAM): {}",
                    cached_whisper_path.display()
                );
                Arc::new(eng)
            }
            Err(e) => {
                tracing::warn!("Whisper model init failed ({e}), starting with fallback engine");
                Arc::new(DeterministicLocalSttEngine::new("warming-up"))
            }
        }
    } else {
        Arc::new(DeterministicLocalSttEngine::new(
            "downloading-whisper-metal",
        ))
    };

    let stt = Arc::new(SttCoordinator::new(
        initial_stt_engine,
        guard.clone(),
        store.clone(),
        bus.clone(),
        cfg.stt.custom_vocabulary.clone(),
    ));

    // Background Obsidian vault indexer & live `notify` watcher.
    let obs_bg = obs_conn.clone();
    std::thread::spawn(move || {
        let _ = obs_bg.index_all_vaults();
        let _watcher = obs_bg.start_watcher().ok();
        loop {
            std::thread::park();
        }
    });

    // Background Tokio runtime driving the IPC daemon host, model
    // auto-bootstrap, Meet probe, platform events, Brain, quiet batching, and
    // the audio/STT cascade.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    rt.block_on(async move {
        // ── v1.1 split-daemon IPC host (`REQ-IPC-01`, `AC-056`) ────────────
        //
        // Serves `UiSnapshot` hydration, streams `MimirEvent` deltas strictly
        // while `client_count > 0` (mirrored onto `bus.set_ui_visible`), and
        // forwards `UiCommand` frames back onto the daemon `EventBus`.
        // Spawned FIRST so its internal reducer is subscribed before any
        // producer below publishes (the `serve` contract).
        let socket_path = match options.socket_path.clone() {
            Some(p) => p,
            None => mimir_ipc::default_socket_path()?,
        };
        let ipc_host = IpcDaemonHost::new(bus.clone());
        let ipc_shutdown = ipc_host.shutdown_handle();
        let ipc_bind_probe = ipc_host.clone();
        let ipc_serve_path = socket_path.clone();
        tokio::spawn(async move {
            if let Err(e) = ipc_host.serve(&ipc_serve_path).await {
                tracing::error!("mimird IPC serve failed: {e:#}");
            }
        });
        // Wait (bounded) until the socket is bound — i.e. the daemon-side
        // reducer is live — before wiring event producers, so client
        // hydration snapshots cover the full daemon event history.
        {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while ipc_bind_probe.socket_path().is_none() {
                if tokio::time::Instant::now() >= deadline {
                    tracing::warn!(
                        "mimird IPC socket at {} not bound after 5s; continuing headless",
                        socket_path.display()
                    );
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        let initial_tuning = cfg.runtime_audio_tuning();
        stt.apply_runtime_tuning(&initial_tuning);
        bus.publish(MimirEvent::AudioTuningUpdated(initial_tuning.clone()));
        let initial_brain_tuning = cfg.runtime_brain_tuning();
        bus.publish(MimirEvent::BrainTuningUpdated(initial_brain_tuning));

        // Auto-download & hot-swap Apple Metal Whisper model on first run (`AC-007`).
        if !cached_whisper_path.is_file() {
            let stt_boot = stt.clone();
            let bus_boot = bus.clone();
            let models_dir_boot = models_dir.clone();
            let boot_tuning = initial_tuning.clone();
            tokio::spawn(async move {
                bus_boot.publish(MimirEvent::Brain(BrainEvent::InterpretationNote {
                    id: EventId::new(),
                    timestamp_ms: now_unix_ms(),
                    utterance_ids: Vec::new(),
                    summary: "First-run setup: downloading Apple Metal STT model (ggml-base.en.bin, ~142 MB)…"
                        .to_string(),
                    extracted_entities: Vec::new(),
                    triggered_searches: Vec::new(),
                }));
                match ensure_default_whisper_model(&models_dir_boot).await {
                    Ok(path) => match WhisperLocalSttEngine::new_lazy(&path) {
                        Ok(eng) => {
                            stt_boot.swap_engine(Arc::new(eng));
                            stt_boot.apply_runtime_tuning(&boot_tuning);
                            bus_boot.publish(MimirEvent::Brain(BrainEvent::InterpretationNote {
                                id: EventId::new(),
                                timestamp_ms: now_unix_ms(),
                                utterance_ids: Vec::new(),
                                summary: "Apple Metal Whisper STT ready (lazy GPU mode) — speak into your mic anytime!"
                                    .to_string(),
                                extracted_entities: Vec::new(),
                                triggered_searches: Vec::new(),
                            }));
                        }
                        Err(e) => tracing::warn!("Failed loading downloaded Whisper model: {e}"),
                    },
                    Err(e) => tracing::warn!("Auto-download of Whisper model failed: {e}"),
                }
            });
        }

        let ws_port = cfg.ui.meet_extension_ws_port;
        let meet_server = meet_probe.clone();
        tokio::spawn(async move {
            let _ = meet_server.serve_localhost(ws_port).await;
        });

        // Dedicated ordered Brain ingestion worker so LLM calls and context
        // prefetch never block the coordinator fast lane (`AudioFrameChunk`
        // streaming partials and `UiCommand`s).
        struct BrainIngestJob {
            utterance_id: UtteranceId,
            text: mimir_core::GuardedText,
            quarantined_secret: bool,
            classification: mimir_core::AddressingClass,
            conf_pct: u8,
            ctx_snap: mimir_core::SituationalContext,
            catalog: Vec<mimir_core::SkillSummary>,
            now_ms: i64,
        }
        let (brain_tx, mut brain_rx) = tokio::sync::mpsc::channel::<BrainIngestJob>(64);
        let brain_worker = brain.clone();
        tokio::spawn(async move {
            while let Some(job) = brain_rx.recv().await {
                let _ = brain_worker
                    .ingest_utterance(
                        job.utterance_id,
                        job.text,
                        job.quarantined_secret,
                        job.classification,
                        job.conf_pct,
                        &job.ctx_snap,
                        &job.catalog,
                        job.now_ms,
                    )
                    .await;
            }
        });

        // Coordinator event subscriber (fast lane: audio partials, addressing
        // classification, and UI commands stay sub-millisecond even while
        // brain/LLM/connector searches run).
        let mut rx = bus.subscribe();
        let brain_direct = brain.clone();
        let ctx_loop = context_engine.clone();
        let skills_loop = skill_registry.clone();
        let gate_loop = policy_gate.clone();
        let guard_loop = guard.clone();
        let meet_sim = meet_probe.clone();
        let stt_sim = stt.clone();
        let bus_sim = bus.clone();
        let ipc_quit = ipc_shutdown.clone();
        let mut cfg_live = cfg.clone();
        let cfg_save_path = cfg_path.clone();
        tokio::spawn(async move {
            loop {
                let ev = match rx.recv().await {
                    Ok(ev) => ev,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            "Coordinator event subscriber lagged by {skipped} events; continuing"
                        );
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                let now = now_unix_ms();
                match ev {
                    MimirEvent::Audio(AudioEvent::AudioFrameChunk {
                        utterance_id,
                        pcm_16k,
                        timestamp_ms,
                        ..
                    }) => {
                        let _ = stt_sim
                            .on_audio_frame(&utterance_id, &pcm_16k, timestamp_ms)
                            .await;
                    }
                    MimirEvent::Transcript(TranscriptEvent::Final {
                        utterance_id,
                        text,
                        quarantined_secret,
                        ..
                    }) => {
                        let catalog = skills_loop.compact_catalog();
                        let dec = ctx_loop.classify_utterance(&utterance_id, &text, &catalog);
                        let conf_pct = (dec.score * 100.0).round() as u8;
                        let ctx_snap = ctx_loop.snapshot();
                        if let Err(err) = brain_tx.try_send(BrainIngestJob {
                            utterance_id,
                            text,
                            quarantined_secret,
                            classification: dec.classification,
                            conf_pct,
                            ctx_snap,
                            catalog,
                            now_ms: now,
                        }) {
                            tracing::warn!("Brain ingest queue saturated ({err}); dropping oldest turn");
                        }
                    }
                    MimirEvent::Ui(cmd) => match cmd {
                        UiCommand::QuitApp => {
                            // Release Apple Metal Whisper residency sets cleanly before process exit
                            // so C++ global ggml_metal_device destructor never hits GGML_ASSERT,
                            // then tear down the IPC socket (removes `mimir.sock`) and exit.
                            stt_sim.swap_engine(Arc::new(DeterministicLocalSttEngine::new("shutdown")));
                            ipc_quit.shutdown();
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            std::process::exit(0);
                        }
                        UiCommand::TriggerPushToTalk => {
                            ctx_loop.arm_push_to_talk_hotkey();
                        }
                        UiCommand::ClearSensitiveCooldown => {
                            guard_loop.clear_cooldown();
                        }
                        UiCommand::SimulateMeetState { in_call, muted } => {
                            meet_sim.update(
                                MeetExtensionPayload {
                                    in_call,
                                    muted,
                                    title: in_call.then(|| "Simulated Google Meet".to_string()),
                                    url: in_call.then(|| "https://meet.google.com/sim-test-call".to_string()),
                                },
                                now,
                            );
                            let _ = ctx_loop.refresh(now).await;
                        }
                        UiCommand::SimulateSpokenUtterance { raw_speech } => {
                            guard_loop.clear_cooldown();
                            let uid = UtteranceId::new();
                            let verdict = guard_loop.sanitize_final(&raw_speech, now);
                            if verdict.text.has_redactions() {
                                bus_sim.publish(MimirEvent::Guard(GuardEvent::SecretRedacted {
                                    utterance_id: Some(uid.clone()),
                                    kinds: verdict.text.redactions().to_vec(),
                                    cooldown_armed_ms: verdict.arm_cooldown_ms,
                                }));
                            }
                            bus_sim.publish(MimirEvent::Transcript(TranscriptEvent::Final {
                                utterance_id: uid,
                                text: verdict.text,
                                quarantined_secret: verdict.quarantine_utterance,
                                language: "en".to_string(),
                                words: Vec::new(),
                                started_at_ms: now - 1_000,
                                ended_at_ms: now,
                                audio_path: None,
                                engine_id: "simulated-voice".to_string(),
                                inference_ms: 1,
                            }));
                        }
                        UiCommand::SubmitTextPrompt { raw_text } => {
                            let safe = guard_loop.sanitize_outbound(&raw_text);
                            let ctx_snap = ctx_loop.snapshot();
                            let brain_req = brain_direct.clone();
                            tokio::spawn(async move {
                                let _ = brain_req
                                    .handle_direct_request(None, &safe, 100, &ctx_snap, now)
                                    .await;
                            });
                        }
                        UiCommand::ResolveUserPrompt {
                            prompt_id,
                            selected_option_id,
                            ..
                        } => {
                            let _ = gate_loop
                                .resolve_prompt(&prompt_id, selected_option_id.as_deref(), now)
                                .await;
                        }
                        UiCommand::UpdateAudioTuning { tuning, persist } => {
                            let clean = tuning.sanitized();
                            stt_sim.apply_runtime_tuning(&clean);
                            cfg_live.apply_runtime_audio_tuning(&clean);
                            bus_sim.publish(MimirEvent::AudioTuningUpdated(clean.clone()));
                            tracing::info!(
                                floor_rms = clean.vad_floor_rms,
                                snr_min = clean.vad_snr_min,
                                start_thr = clean.speech_start_threshold,
                                end_thr = clean.speech_end_threshold,
                                start_frames = clean.speech_start_frames,
                                hangover_ms = clean.hangover_silence_ms,
                                agc_max = clean.agc_max_gain,
                                partial_ms = clean.partial_stride_ms,
                                persist,
                                "Applied runtime audio/VAD/STT tuning"
                            );
                            if persist {
                                if let Err(err) = cfg_live.save(&cfg_save_path) {
                                    tracing::warn!(
                                        "Failed persisting audio tuning to {}: {err}",
                                        cfg_save_path.display()
                                    );
                                }
                            }
                        }
                        UiCommand::UpdateBrainTuning { tuning, persist } => {
                            let clean = tuning.sanitized();
                            brain_direct.apply_runtime_tuning(&clean, now);
                            cfg_live.apply_runtime_brain_tuning(&clean);
                            bus_sim.publish(MimirEvent::BrainTuningUpdated(clean.clone()));
                            tracing::info!(
                                hot_utts = clean.hot_window_max_utterances,
                                hot_age_s = clean.hot_window_max_age_secs,
                                max_tokens = clean.max_context_tokens,
                                max_episodes = clean.recent_episode_summaries_max,
                                quiet_ms = clean.batch_quiet_window_ms,
                                word_thr = clean.batch_word_threshold,
                                coalesce_ms = clean.block_coalesce_window_ms,
                                reel_ms = clean.adhd_reel_min_update_interval_ms,
                                prefetch_s = clean.prefetch_cooldown_secs,
                                persist,
                                "Applied runtime sliding-window & brain tuning"
                            );
                            if persist {
                                if let Err(err) = cfg_live.save(&cfg_save_path) {
                                    tracing::warn!(
                                        "Failed persisting brain tuning to {}: {err}",
                                        cfg_save_path.display()
                                    );
                                }
                            }
                        }
                        UiCommand::ClearContextWindow => {
                            brain_direct.clear_context_window(now);
                            tracing::info!("Cleared sliding context window via UI command");
                        }
                        UiCommand::OpenContextTarget(target) => match target {
                            OpenTarget::Url(url) | OpenTarget::AppDeepLink(url) => {
                                let _ = gate_loop
                                    .evaluate_and_execute(
                                        ActionRequest::OpenUrl {
                                            url,
                                            label: "Context Card".to_string(),
                                            origin: ActionOrigin::VerifiedUserUiInput,
                                        },
                                        now,
                                    )
                                    .await;
                            }
                            OpenTarget::LocalFile(path) => {
                                let _ = gate_loop
                                    .evaluate_and_execute(
                                        ActionRequest::OpenFile {
                                            path,
                                            prefer_obsidian: true,
                                            origin: ActionOrigin::VerifiedUserUiInput,
                                        },
                                        now,
                                    )
                                    .await;
                            }
                            OpenTarget::None => {}
                        },
                        _ => {}
                    },
                    _ => {}
                }
            }
        });

        // ── v1.1 zero-poll platform listeners (`REQ-PLT-01`, `AC-058`) ──────
        //
        // The v1.0 2-second hardware/power polling ticker (periodic
        // `list_hardware_input_devices()` enumeration + wall-vs-monotonic
        // clock diffing) is replaced by the interrupt-driven
        // `PlatformEventStream`: on macOS, native CoreAudio
        // `AudioObjectAddPropertyListener` callbacks plus IOKit sleep/wake
        // notifications push events; everywhere else the deterministic
        // channel-driven backend keeps the downstream contract identical.
        // Zero periodic device polling remains in the daemon.
        let audio_reattach = Arc::new(AudioReattachSignal::default());
        let (platform_stream, mut platform_rx) = PlatformEventStream::spawn();
        tracing::debug!(
            native_backend = platform_stream.is_native_backend(),
            polling_interval = ?PlatformEventStream::POLLING_INTERVAL,
            "zero-poll platform event stream active"
        );
        let reattach_platform = audio_reattach.clone();
        tokio::spawn(async move {
            while let Some(monitor_evt) = platform_rx.recv().await {
                match monitor_evt {
                    SystemMonitorEvent::PowerLifecycle(PowerLifecycleEvent::SystemWoke) => {
                        tracing::info!(
                            "System sleep/wake detected: re-attaching microphone"
                        );
                        reattach_platform.request(true);
                    }
                    SystemMonitorEvent::DeviceTopology(change) => {
                        tracing::info!(
                            "Input device topology changed (added {:?}, removed {:?}): re-reconciling microphone",
                            change.added_uids,
                            change.removed_uids
                        );
                        reattach_platform.request(false);
                    }
                }
            }
        });

        // Consolidated product tick: context refresh (calendar / Meet
        // windows), brain quiet-batch settling, and idle Metal STT unload
        // (`SPEC-04`). Hardware/power polling no longer lives here (see the
        // platform stream above).
        let brain_tick = brain.clone();
        let ctx_tick = context_engine.clone();
        let skills_tick = skill_registry.clone();
        let stt_tick = stt.clone();
        let idle_unload_ms = i64::from(cfg.stt.unload_after_idle_mins.unwrap_or(2)) * 60_000;
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(PRODUCT_TICK_SECS));
            loop {
                interval.tick().await;
                let now = now_unix_ms();
                let ctx_snap = ctx_tick.refresh(now).await.unwrap_or_default();
                let catalog = skills_tick.compact_catalog();
                let _ = brain_tick.on_quiet_tick(&ctx_snap, &catalog, now).await;
                if idle_unload_ms > 0 {
                    stt_tick.maybe_unload_idle(now, idle_unload_ms);
                }
            }
        });

        // ── Audio capture & 4-stage cascade worker (`AC-052`/`AC-053`) ─────
        //
        // Stage-0 (pre-resampler noise-floor gate + 3 s raw pre-roll) lives
        // inside `StreamingResampler`; Stage-1 (`earshot` micro-VAD withhold
        // + edge wakeup) inside `SpeechSegmentPipeline`; Stage-2
        // (spoken-language gate) + Stage-3 (full STT + guard) inside the
        // `SttCoordinator`. The worker parks on the `AudioWakeNotify` edge
        // while the cascade sleeps (`SPEC-00` §5.2), with live microphone
        // switching plus macOS sleep/wake and USB mic hot-plug recovery
        // (`SPEC-07`, `REQ-UI-07`).
        // Dedicated STT finalizer worker: decouples Metal Whisper inference
        // and SQLite utterance writes from the real-time `cpal` audio capture
        // loop so the lock-free mic ring buffer never overflows during STT.
        let (stt_seg_tx, mut stt_seg_rx) =
            tokio::sync::mpsc::channel::<mimir_audio::CompletedSegment>(32);
        let stt_finalizer = stt.clone();
        tokio::spawn(async move {
            while let Some(seg) = stt_seg_rx.recv().await {
                let _ = stt_finalizer
                    .on_speech_ended(
                        &seg.utterance_id,
                        &seg.pcm_16k,
                        seg.started_at_ms,
                        seg.ended_at_ms,
                        seg.audio_path,
                    )
                    .await;
            }
        });

        let mut pipeline = SpeechSegmentPipeline::new(
            cfg.audio.clone(),
            Some(data_dir.join("audio")),
            Box::new(EnergySpectralVad::from_tuning(&initial_tuning)),
            store.clone(),
            bus.clone(),
        );
        let wake_notify = pipeline.wake_notify();
        let mut ctrl_rx = bus.subscribe();
        let reattach_signal = audio_reattach.clone();
        let mut observed_reattach_gen = reattach_signal.generation();
        let mut device_selector = DeviceSelector::new(
            cfg.audio.pinned_device_uid.clone(),
            cfg.audio.fallback_device_uids.clone(),
        );
        let mut active_device_uid: Option<String> = None;
        let mut active_stream: Option<(LiveMicCaptureHandle, HeapCons<f32>)> = None;
        let mut resampler: Option<StreamingResampler> = None;
        let mut scratch = vec![0.0f32; 8192];
        let mut pcm_16k_buf = Vec::with_capacity(4096);

        // Initial attach: resolve pinned -> configured fallbacks -> system default and
        // publish `AudioEvent::DeviceAttached` so clients show the real active mic.
        reconcile_microphone(
            &mut device_selector,
            true,
            &mut active_device_uid,
            &mut active_stream,
            &bus,
        );

        loop {
            while let Ok(ev) = ctrl_rx.try_recv() {
                match ev {
                    MimirEvent::Guard(GuardEvent::ScrubUtteranceAudio { utterance_id }) => {
                        let _ = pipeline.scrub_utterance_audio(&utterance_id);
                    }
                    MimirEvent::Ui(UiCommand::UpdateAudioTuning { tuning, .. }) => {
                        pipeline.apply_runtime_tuning(&tuning);
                    }
                    MimirEvent::Ui(UiCommand::SelectMicrophone { device_uid }) => {
                        device_selector.pinned_uid = Some(device_uid);
                        reconcile_microphone(
                            &mut device_selector,
                            true,
                            &mut active_device_uid,
                            &mut active_stream,
                            &bus,
                        );
                        resampler = None;
                    }
                    _ => {}
                }
            }

            // Sleep/wake or input hot-plug signal from the zero-poll platform
            // event stream: cleanly re-attach the desired microphone. A system
            // wake forces a full stream rebuild even when the device list is
            // unchanged, because CoreAudio streams can come back silent after
            // a sleep transition.
            let reattach_gen = reattach_signal.generation();
            if reattach_gen != observed_reattach_gen {
                observed_reattach_gen = reattach_gen;
                let force_restart = reattach_signal.take_force_restart();
                tracing::info!(
                    "Re-attaching microphone after wake/hot-plug (force_restart={force_restart})"
                );
                reconcile_microphone(
                    &mut device_selector,
                    force_restart,
                    &mut active_device_uid,
                    &mut active_stream,
                    &bus,
                );
                resampler = None;
            }

            if bus.is_privacy_paused() {
                if active_stream.is_some() {
                    active_stream = None;
                    resampler = None;
                    bus.publish(MimirEvent::Audio(AudioEvent::CapturePaused {
                        reason: mimir_core::PauseReason::UserPrivacyToggle,
                    }));
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            } else if active_stream.is_none() {
                // Resume after privacy pause, or retry while no input device is
                // attached (e.g. USB mic not yet replugged).
                reconcile_microphone(
                    &mut device_selector,
                    true,
                    &mut active_device_uid,
                    &mut active_stream,
                    &bus,
                );
                resampler = None;
            }

            if let Some((ref handle, ref mut cons)) = active_stream {
                let read_n = cons.pop_slice(&mut scratch);
                if read_n > 0 {
                    let raw_chunk = &scratch[..read_n];
                    // Stage-0 pre-resampler noise-floor gate (`REQ-AUD-06`,
                    // `AC-052`): the gate, 3 s raw pre-roll ring, and
                    // retroactive onset flush now live inside the
                    // `StreamingResampler` itself, so every popped chunk is
                    // simply fed through it — dead-silence chunks bypass all
                    // decimation work while room-tone onsets retroactively
                    // resample the pre-roll so the first word is never lost.
                    let needs_new = resampler
                        .as_ref()
                        .map(|r| r.source_rate() != handle.sample_rate)
                        .unwrap_or(true);
                    if needs_new {
                        resampler = StreamingResampler::new(handle.sample_rate).ok();
                    }
                    if let Some(ref mut r) = resampler {
                        if r.process_into(raw_chunk, &mut pcm_16k_buf).is_ok()
                            && !pcm_16k_buf.is_empty()
                        {
                            let now = now_unix_ms();
                            if let Ok(completed) =
                                pipeline.push_samples(&pcm_16k_buf, now)
                            {
                                for seg in completed {
                                    if let Err(err) = stt_seg_tx.try_send(seg) {
                                        tracing::warn!(
                                            "STT finalizer queue saturated ({err}); dropping segment"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // v1.1 adaptive cadence (`SPEC-00` §5.2): while the Stage-1
            // `earshot` cascade is asleep and no client has the HUD open,
            // park on the `AudioWakeNotify` edge with the bounded ~170 ms
            // idle quantum — a voice onset fires the edge immediately, and
            // the timeout keeps Stage-0 fed (it must observe raw chunks to
            // gate silence and maintain the 3 s pre-roll) while bounding
            // capture-ring latency. Awake speech keeps the v1.0 interactive
            // cadence.
            match audio_worker_cadence(
                pipeline.is_stage1_awake(),
                bus.is_ui_visible(),
                pipeline.is_speech_active(),
            ) {
                WorkerCadence::Interactive => {
                    tokio::time::sleep(Duration::from_millis(INTERACTIVE_CADENCE_MS)).await;
                }
                WorkerCadence::ParkedOnWake => {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(IDLE_WAKE_QUANTUM_MS),
                        wake_notify.notified(),
                    )
                    .await;
                }
            }
        }
    })
}

/// Resolves bundled `skills/` or `plugins/` directories inside `Mimir.app/Contents/Resources/`
/// when launched as a native macOS app bundle, falling back to `./<name>` in local dev builds.
fn resolve_bundled_dir(name: &str) -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(macos_dir) = exe.parent() {
            let bundle_res = macos_dir.join("../Resources").join(name);
            if bundle_res.is_dir() {
                return bundle_res;
            }
        }
    }
    PathBuf::from(name)
}

/// Re-resolves the desired microphone via `DeviceSelector` (pinned mic -> configured
/// fallbacks -> system default), (re)attaches the lock-free capture stream, and publishes
/// `AudioEvent::DeviceAttached` / `AudioEvent::DeviceFallback` / `AudioEvent::DeviceUnavailable`
/// so clients' status strips always reflect the active input (`SPEC-01` `REQ-AUD-01`,
/// `SPEC-07` `REQ-UI-07`).
///
/// `force_restart` rebuilds the `cpal` stream even when the selected device is unchanged —
/// required after macOS sleep/wake, where CoreAudio streams can come back silent. While a
/// privacy pause is active the stream lifecycle is owned by the pause/resume path, so only
/// the resolved device is recorded for the upcoming resume.
fn reconcile_microphone(
    device_selector: &mut DeviceSelector,
    force_restart: bool,
    active_device_uid: &mut Option<String>,
    active_stream: &mut Option<(LiveMicCaptureHandle, HeapCons<f32>)>,
    bus: &EventBus,
) {
    let devices = list_hardware_input_devices();
    match device_selector.reconcile(&devices) {
        Some((dev, evt)) => {
            if let Some(evt) = evt {
                bus.publish(MimirEvent::Audio(evt));
            }
            let needs_stream = force_restart
                || active_stream.is_none()
                || active_device_uid.as_deref() != Some(dev.uid.as_str());
            if !needs_stream {
                return;
            }
            *active_device_uid = Some(dev.uid.clone());
            if bus.is_privacy_paused() {
                *active_stream = None;
                return;
            }
            // Drop the previous stream first so CoreAudio fully releases the old device.
            *active_stream = None;
            match start_lock_free_mic_stream(Some(dev.uid.as_str()), 64_000) {
                Ok(stream) => *active_stream = Some(stream),
                Err(e) => {
                    *active_device_uid = None;
                    tracing::warn!("Failed attaching microphone {}: {e}", dev.display_name);
                }
            }
        }
        None => {
            // Every input device vanished (e.g. USB hub unplugged): surface it once.
            let last_uid = active_device_uid.take();
            if last_uid.is_some() || active_stream.is_some() {
                bus.publish(MimirEvent::Audio(AudioEvent::DeviceUnavailable {
                    missing_uid: last_uid
                        .or_else(|| device_selector.pinned_uid.clone())
                        .unwrap_or_else(|| "system-default-input".to_string()),
                }));
            }
            *active_stream = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cadence_parks_only_in_full_silence() {
        // Asleep cascade + closed HUD + no utterance -> parked on the wake edge.
        assert_eq!(
            audio_worker_cadence(false, false, false),
            WorkerCadence::ParkedOnWake
        );
        // Any of: awake cascade, open HUD (attached IPC client), or an active
        // utterance keeps the interactive cadence.
        assert_eq!(
            audio_worker_cadence(true, false, false),
            WorkerCadence::Interactive
        );
        assert_eq!(
            audio_worker_cadence(false, true, false),
            WorkerCadence::Interactive
        );
        assert_eq!(
            audio_worker_cadence(false, false, true),
            WorkerCadence::Interactive
        );
        assert_eq!(
            audio_worker_cadence(true, true, true),
            WorkerCadence::Interactive
        );
    }

    #[test]
    fn idle_quantum_widens_the_v1_0_poll() {
        // SPEC-00 §5.2: the idle quantum is the widened DMA buffer window
        // (85–170 ms) — strictly wider than the v1.0 64 ms poll, and the
        // interactive cadence stays at v1.0's 32 ms.
        const { assert!(IDLE_WAKE_QUANTUM_MS >= 170) };
        assert_eq!(INTERACTIVE_CADENCE_MS, 32);
    }

    #[test]
    fn reattach_signal_force_restart_is_sticky() {
        let sig = AudioReattachSignal::default();
        assert_eq!(sig.generation(), 0);
        sig.request(false);
        assert_eq!(sig.generation(), 1);
        assert!(!sig.take_force_restart());
        sig.request(true);
        assert_eq!(sig.generation(), 2);
        assert!(sig.take_force_restart());
        assert!(!sig.take_force_restart());
    }

    #[test]
    fn bundled_dir_falls_back_to_cwd_in_dev_builds() {
        // Not running inside an .app bundle here, so the plain relative
        // fallback must kick in.
        assert_eq!(resolve_bundled_dir("skills"), PathBuf::from("skills"));
    }
}
