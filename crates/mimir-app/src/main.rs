//! `mimir`: Background macOS Apple Silicon menu bar daemon & Popover HUD (`SPEC-00`–`SPEC-11`).
//!
//! Helpful CLI flags for testing & diagnostics:
//! - `mimir`                        : Launch menu bar daemon (HUD pinned when `ui.start_pinned`)
//! - `mimir --open`                 : Launch with top-right Popover HUD immediately open & pinned
//! - `mimir --background`           : Launch quietly in the menu bar with the HUD closed (login-item mode)
//! - `mimir --install-login-item`   : Install the macOS LaunchAgent so Mimir starts at login (`--background`)
//! - `mimir --uninstall-login-item` : Remove the Mimir macOS LaunchAgent login item
//! - `mimir --doctor`               : Run live diagnostics on mic inputs, Metal STT model, gws crate, Obsidian, slmrs, and guard
//! - `mimir --download-model`       : Download default local Apple Metal Whisper model (`ggml-base.en.bin`, ~142 MB)
//! - `mimir --headless-check`       : Fast non-GUI startup check

use anyhow::Result;
use mimir_actions::PolicyGate;
use mimir_audio::{
    list_hardware_input_devices, start_lock_free_mic_stream, DeviceSelector, EnergySpectralVad,
    LiveMicCaptureHandle, SpeechSegmentPipeline, StreamingResampler,
};
use mimir_brain::{GeminiLlmProvider, LlmRouter, LocalHeuristicLlmProvider, SlidingWindowBrain};
use mimir_connectors::{
    load_plugin_descriptors_dir, CliStructuredConnector, GoogleWorkspaceCrateConnector,
    GwsTransportBackend, LiveGwsHttpTransport, McpStreamableHttpConnector, ObsidianVaultConnector,
};
use mimir_context::ContextEngine;
use mimir_core::{
    ActionOrigin, ActionRequest, AudioEvent, BrainEvent, ContextConnector, ContextProbe,
    ContextQuery, EventBus, EventId, GuardEvent, MimirConfig, MimirEvent, MimirStore, OpenTarget,
    RetrievalMode, SttEngine, TranscriptEvent, UiCommand, UtteranceId,
};
use mimir_guard::SpeechGuard;
use mimir_platform::{
    configure_macos_accessory_app, install_macos_launch_agent, uninstall_macos_launch_agent,
    DesktopActionExecutor, GoogleMeetCompanionProbe, MeetExtensionPayload, PowerLifecycleEvent,
    SystemMonitorEvent, SystemPowerAndDeviceMonitor,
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
use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Cross-task signal from the `SystemPowerAndDeviceMonitor` 2-second tick loop to the
/// audio capture worker: bumping `generation` requests a microphone re-reconcile, and
/// `force_restart` marks a sleep/wake transition where the `cpal` stream must be rebuilt
/// even though the input device list is unchanged (`SPEC-07`, `REQ-UI-07`).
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

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "Mimir — Ambient Apple Silicon Menu Bar Audio & Context Companion\n\n\
             Usage:\n  \
               mimir                        Launch in macOS menu bar\n  \
               mimir --open                 Launch with top-right Popover HUD open & pinned\n  \
               mimir --background           Launch quietly in the menu bar with HUD closed (login-item mode)\n  \
               mimir --install-login-item   Install macOS LaunchAgent so Mimir starts at login\n  \
               mimir --uninstall-login-item Remove the Mimir macOS LaunchAgent login item\n  \
               mimir --doctor               Run live diagnostics across mic, STT, gws, Obsidian, slmrs, and guard\n  \
               mimir --download-model       Download local Apple Metal STT model (ggml-base.en.bin)\n  \
               mimir --headless-check       Fast non-GUI smoke check"
        );
        return Ok(());
    }

    let headless_smoke = args.iter().any(|a| a == "--headless-check");
    let run_doctor = args.iter().any(|a| a == "--doctor");
    let download_only = args.iter().any(|a| a == "--download-model");
    let force_open = args.iter().any(|a| a == "--open");
    let background_mode = args.iter().any(|a| a == "--background");
    let install_login_item = args.iter().any(|a| a == "--install-login-item");
    let uninstall_login_item = args.iter().any(|a| a == "--uninstall-login-item");

    let data_dir = MimirConfig::default_data_dir();
    let models_dir = cfg_models_dir(&data_dir);

    if download_only {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let model_path = rt.block_on(async {
            println!(
                "Downloading {} to {} ...",
                DEFAULT_WHISPER_MODEL_FILENAME,
                models_dir.display()
            );
            ensure_default_whisper_model(&models_dir).await
        })?;
        println!("Model ready at: {}", model_path.display());
        return Ok(());
    }

    // macOS LaunchAgent login-item management (`SPEC-07`, `REQ-UI-08`): plain `std::fs`
    // plist writes with zero `launchctl` / shell spawns. `launchd` picks the plist up at
    // login (RunAtLoad) and starts Mimir with `--background` so the HUD stays closed.
    if install_login_item || uninstall_login_item {
        if install_login_item {
            let exe = std::env::current_exe()?;
            let plist = install_macos_launch_agent(&exe)?;
            println!("Installed Mimir login item (LaunchAgent): {}", plist.display());
            println!("Mimir will start quietly in the menu bar at login (RunAtLoad, KeepAlive off).");
        }
        if uninstall_login_item {
            if uninstall_macos_launch_agent()? {
                println!("Removed Mimir login item (LaunchAgent).");
            } else {
                println!("No Mimir login item (LaunchAgent) was installed.");
            }
        }
        return Ok(());
    }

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
    let mut slmrs_conn_opt: Option<Arc<dyn ContextConnector>> = None;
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
                    let is_slmrs = desc.plugin.id == "slmrs";
                    if let Ok(c) = CliStructuredConnector::from_descriptor(desc, guard.clone()) {
                        let arc_c: Arc<dyn ContextConnector> = Arc::new(c);
                        if is_slmrs {
                            slmrs_conn_opt = Some(arc_c.clone());
                        }
                        connectors.push(arc_c);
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

    if headless_smoke {
        let mics = list_hardware_input_devices();
        tracing::info!(
            "Mimir headless check OK: {} audio inputs detected, {} skills registered",
            mics.len(),
            skill_registry.compact_catalog().len()
        );
        return Ok(());
    }

    if run_doctor {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        return rt.block_on(run_live_doctor(
            &cfg,
            &models_dir,
            &guard,
            &gws_transport,
            &obs_conn,
            slmrs_conn_opt,
            &skill_registry,
        ));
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

    let fast_llm: Arc<dyn mimir_core::LlmProvider> =
        if cfg.brain.fast_provider == "heuristic-local" {
            Arc::new(LocalHeuristicLlmProvider)
        } else {
            Arc::new(GeminiLlmProvider::new(cfg.brain.gemini_fast_model.clone()))
        };
    let deep_llm: Arc<dyn mimir_core::LlmProvider> =
        if cfg.brain.deep_provider == "heuristic-local" {
            Arc::new(LocalHeuristicLlmProvider)
        } else {
            Arc::new(GeminiLlmProvider::new(cfg.brain.gemini_deep_model.clone()))
        };
    let router = Arc::new(LlmRouter::new(fast_llm, deep_llm));

    let brain = Arc::new(SlidingWindowBrain::new(
        cfg.brain.clone(),
        router,
        skill_runner,
        connectors,
        guard.clone(),
        bus.clone(),
    ));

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
        Arc::new(DeterministicLocalSttEngine::new("downloading-whisper-metal"))
    };

    let stt = Arc::new(SttCoordinator::new(
        initial_stt_engine,
        guard.clone(),
        store.clone(),
        bus.clone(),
        cfg.stt.custom_vocabulary.clone(),
    ));

    let available_mics: Vec<String> = list_hardware_input_devices()
        .into_iter()
        .map(|d| d.display_name)
        .collect();

    configure_macos_accessory_app();

    // Background Obsidian vault indexer & live `notify` watcher.
    let obs_bg = obs_conn.clone();
    std::thread::spawn(move || {
        let _ = obs_bg.index_all_vaults();
        let _watcher = obs_bg.start_watcher().ok();
        loop {
            std::thread::park();
        }
    });

    // Background Tokio runtime driving model auto-bootstrap, Meet probe, Brain, and Audio/STT.
    let bg_bus = bus.clone();
    let bg_cfg = cfg.clone();
    let bg_store = store.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        rt.block_on(async move {
            // Auto-download & hot-swap Apple Metal Whisper model on first run (`AC-007`)!
            if !cached_whisper_path.is_file() {
                let stt_boot = stt.clone();
                let bus_boot = bg_bus.clone();
                let models_dir_boot = models_dir.clone();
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

            let ws_port = bg_cfg.ui.meet_extension_ws_port;
            let meet_server = meet_probe.clone();
            tokio::spawn(async move {
                let _ = meet_server.serve_localhost(ws_port).await;
            });

            // Coordinator event subscriber
            let mut rx = bg_bus.subscribe();
            let brain_loop = brain.clone();
            let ctx_loop = context_engine.clone();
            let skills_loop = skill_registry.clone();
            let gate_loop = policy_gate.clone();
            let guard_loop = guard.clone();
            let meet_sim = meet_probe.clone();
            let stt_sim = stt.clone();
            let bus_sim = bg_bus.clone();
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
                            let _ = brain_loop
                                .ingest_utterance(
                                    utterance_id,
                                    text,
                                    quarantined_secret,
                                    dec.classification,
                                    conf_pct,
                                    &ctx_snap,
                                    &catalog,
                                    now,
                                )
                                .await;
                        }
                        MimirEvent::Ui(cmd) => match cmd {
                            UiCommand::QuitApp => {
                                // Release Apple Metal Whisper residency sets cleanly before process exit
                                // so C++ global ggml_metal_device destructor never hits GGML_ASSERT.
                                stt_sim.swap_engine(Arc::new(DeterministicLocalSttEngine::new("shutdown")));
                                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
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
                                let _ = brain_loop
                                    .handle_direct_request(None, &safe, 100, &ctx_snap, now)
                                    .await;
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

            // Cross-task microphone re-attach signal (power/device monitor -> audio worker).
            let audio_reattach = Arc::new(AudioReattachSignal::default());

            // Periodic quiet-batch, context refresh, idle Metal STT unload, and system
            // sleep/wake + input hot-plug recovery loop (`SPEC-07`, `REQ-UI-07`).
            let brain_tick = brain.clone();
            let ctx_tick = context_engine.clone();
            let skills_tick = skill_registry.clone();
            let stt_tick = stt.clone();
            let reattach_tick = audio_reattach.clone();
            let idle_unload_ms = i64::from(bg_cfg.stt.unload_after_idle_mins.unwrap_or(2)) * 60_000;
            tokio::spawn(async move {
                let mut power_monitor = SystemPowerAndDeviceMonitor::new();
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
                loop {
                    interval.tick().await;
                    let now = now_unix_ms();

                    // Detect macOS sleep/wake (wall clock ran > 4 s ahead of the frozen
                    // monotonic clock across this tick) and USB mic hot-plug topology
                    // changes, then ask the audio worker to re-attach the desired
                    // microphone so capture resumes without user interaction
                    // (`AudioEvent::DeviceAttached` / `AudioEvent::DeviceFallback`).
                    let input_uids: Vec<String> = list_hardware_input_devices()
                        .into_iter()
                        .map(|d| d.uid)
                        .collect();
                    for monitor_evt in power_monitor.tick(&input_uids) {
                        match monitor_evt {
                            SystemMonitorEvent::PowerLifecycle(PowerLifecycleEvent::SystemWoke) => {
                                tracing::info!(
                                    "System sleep/wake detected: re-attaching microphone"
                                );
                                reattach_tick.request(true);
                            }
                            SystemMonitorEvent::DeviceTopology(change) => {
                                tracing::info!(
                                    "Input device topology changed (added {:?}, removed {:?}): re-reconciling microphone",
                                    change.added_uids,
                                    change.removed_uids
                                );
                                reattach_tick.request(false);
                            }
                        }
                    }

                    let ctx_snap = ctx_tick.refresh(now).await.unwrap_or_default();
                    let catalog = skills_tick.compact_catalog();
                    let _ = brain_tick.on_quiet_tick(&ctx_snap, &catalog, now).await;
                    if idle_unload_ms > 0 {
                        stt_tick.maybe_unload_idle(now, idle_unload_ms);
                    }
                }
            });

            // Audio capture & VAD segmenter worker with live microphone switching plus
            // macOS sleep/wake and USB mic hot-plug recovery (`SPEC-07`, `REQ-UI-07`).
            let mut pipeline = SpeechSegmentPipeline::new(
                bg_cfg.audio.clone(),
                Some(data_dir.join("audio")),
                Box::new(EnergySpectralVad::default()),
                bg_store,
                bg_bus.clone(),
            );
            let mut ctrl_rx = bg_bus.subscribe();
            let reattach_signal = audio_reattach.clone();
            let mut observed_reattach_gen = reattach_signal.generation();
            let mut device_selector = DeviceSelector::new(
                bg_cfg.audio.pinned_device_uid.clone(),
                bg_cfg.audio.fallback_device_uids.clone(),
            );
            let mut active_device_uid: Option<String> = None;
            let mut active_stream: Option<(LiveMicCaptureHandle, HeapCons<f32>)> = None;
            let mut resampler: Option<StreamingResampler> = None;
            let mut scratch = vec![0.0f32; 8192];
            let mut pcm_16k_buf = Vec::with_capacity(4096);

            // Initial attach: resolve pinned -> configured fallbacks -> system default and
            // publish `AudioEvent::DeviceAttached` so the HUD shows the real active mic.
            reconcile_microphone(
                &mut device_selector,
                true,
                &mut active_device_uid,
                &mut active_stream,
                &bg_bus,
            );

            loop {
                while let Ok(ev) = ctrl_rx.try_recv() {
                    match ev {
                        MimirEvent::Guard(GuardEvent::ScrubUtteranceAudio { utterance_id }) => {
                            let _ = pipeline.scrub_utterance_audio(&utterance_id);
                        }
                        MimirEvent::Ui(UiCommand::SelectMicrophone { device_uid }) => {
                            device_selector.pinned_uid = Some(device_uid);
                            reconcile_microphone(
                                &mut device_selector,
                                true,
                                &mut active_device_uid,
                                &mut active_stream,
                                &bg_bus,
                            );
                            resampler = None;
                        }
                        _ => {}
                    }
                }

                // Sleep/wake or input hot-plug signal from the periodic monitor loop:
                // cleanly re-attach the desired microphone. A system wake forces a full
                // stream rebuild even when the device list is unchanged, because
                // CoreAudio streams can come back silent after a sleep transition.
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
                        &bg_bus,
                    );
                    resampler = None;
                }

                if bg_bus.is_privacy_paused() {
                    if active_stream.is_some() {
                        active_stream = None;
                        resampler = None;
                        bg_bus.publish(MimirEvent::Audio(AudioEvent::CapturePaused {
                            reason: mimir_core::PauseReason::UserPrivacyToggle,
                        }));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    continue;
                } else if active_stream.is_none() {
                    // Resume after privacy pause, or retry while no input device is
                    // attached (e.g. USB mic not yet replugged).
                    reconcile_microphone(
                        &mut device_selector,
                        true,
                        &mut active_device_uid,
                        &mut active_stream,
                        &bg_bus,
                    );
                    resampler = None;
                }

                if let Some((ref handle, ref mut cons)) = active_stream {
                    let read_n = cons.pop_slice(&mut scratch);
                    if read_n > 0 {
                        let raw_chunk = &scratch[..read_n];
                        // Stage-0 pre-resample silence shortcut when idle & HUD hidden:
                        // skips resampling + VAD framing on dead-quiet chunks (< -48 dBFS).
                        let skip_silence = !pipeline.is_speech_active()
                            && !bg_bus.is_ui_visible()
                            && {
                                let mean_sq = raw_chunk.iter().map(|s| s * s).sum::<f32>()
                                    / (read_n as f32);
                                mean_sq < (0.004 * 0.004)
                            };

                        if !skip_silence {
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
                                            let _ = stt
                                                .on_speech_ended(
                                                    &seg.utterance_id,
                                                    &seg.pcm_16k,
                                                    seg.started_at_ms,
                                                    seg.ended_at_ms,
                                                    seg.audio_path,
                                                )
                                                .await;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // Adaptive wake cadence: 32 ms during active speech or open HUD, 64 ms when idle.
                let sleep_ms = if pipeline.is_speech_active() || bg_bus.is_ui_visible() {
                    32
                } else {
                    64
                };
                tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)).await;
            }
        });
    });

    // `--background` (login-item mode) overrides `start_pinned` so LaunchAgent startup
    // stays quietly in the menu bar without popping the HUD (`SPEC-07`, `REQ-UI-08`).
    let start_pinned = (cfg.ui.start_pinned || force_open) && !background_mode;
    mimir_ui::launch_menubar_hud(bus, cfg.ui.width, cfg.ui.height, start_pinned, available_mics);
    Ok(())
}

fn cfg_models_dir(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("models")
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
/// so the HUD status strip and menu bar icon always reflect the active input
/// (`SPEC-01` `REQ-AUD-01`, `SPEC-07` `REQ-UI-07`).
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

async fn run_live_doctor(
    cfg: &MimirConfig,
    models_dir: &std::path::Path,
    guard: &Arc<SpeechGuard>,
    gws_transport: &Arc<LiveGwsHttpTransport>,
    obs_conn: &Arc<ObsidianVaultConnector>,
    slmrs_conn: Option<Arc<dyn ContextConnector>>,
    skill_registry: &Arc<SkillRegistry>,
) -> Result<()> {
    println!("=== Mimir Live System & Connector Doctor ===\n");

    // 1. Audio Input Devices (`cpal` / CoreAudio)
    let mics = list_hardware_input_devices();
    println!("[1/6] Audio Inputs (CoreAudio / cpal): {} detected", mics.len());
    for m in &mics {
        let def = if m.is_default { " (default)" } else { "" };
        println!("      - {}{}", m.display_name, def);
    }
    if mics.is_empty() {
        println!("      (Note: run from macOS Terminal/iTerm2 outside sandboxed shells to grant Microphone access)");
    }

    // 2. Post-STT Secret & PIN Redaction Guard (`SPEC-11`)
    let t0 = Instant::now();
    let sample = guard.sanitize_final("Hold on, my PIN is four eight two nine", 1_000);
    let us = t0.elapsed().as_secs_f64() * 1_000_000.0;
    guard.clear_cooldown();
    println!(
        "[2/6] Post-STT Secret Guard (SPEC-11): OK in {:.1} µs -> \"{}\"",
        us,
        sample.text.as_str()
    );

    // 3. Local Apple Metal Whisper Model (`SPEC-02`)
    let model_file = models_dir.join(DEFAULT_WHISPER_MODEL_FILENAME);
    if model_file.is_file() {
        let mb = std::fs::metadata(&model_file)?.len() as f64 / 1_048_576.0;
        println!(
            "[3/6] Local Apple Metal STT Model: READY ({:.1} MB at {})",
            mb,
            model_file.display()
        );
    } else {
        println!(
            "[3/6] Local Apple Metal STT Model: NOT DOWNLOADED YET (will auto-download on `mimir` launch or via `cargo run -p mimir-app -- --download-model`)"
        );
    }

    // 4. Embedded `google-workspace` Rust Crate (`SPEC-05`, `ADR-006`)
    let work_auth = gws_transport.is_authenticated(&cfg.connectors.gws_default_config_dir);
    println!(
        "[4/6] Embedded google-workspace Crate ({}): {}",
        cfg.connectors.gws_default_config_dir.display(),
        if work_auth {
            "credentials.enc FOUND (in-process AES-256-GCM ready)"
        } else {
            "credentials.enc not found"
        }
    );

    // 5. Obsidian Vaults (`SPEC-05`)
    if cfg.connectors.obsidian_vaults.is_empty() {
        println!("[5/6] Obsidian Vaults: none configured");
    } else {
        for v in &cfg.connectors.obsidian_vaults {
            println!("[5/6] Obsidian Vault configured: {}", v.display());
        }
        let _ = obs_conn;
    }

    // 6. Skills & `slmrs` Plugin Descriptor (`SPEC-10`)
    let skill_count = skill_registry.compact_catalog().len();
    println!(
        "[6/6] Verbal Skill Catalog: {} skills indexed (progressive disclosure)",
        skill_count
    );
    if let Some(slmrs) = slmrs_conn {
        let t_slm = Instant::now();
        let hits = slmrs
            .search(&ContextQuery {
                query_text: guard.sanitize_outbound("Dioxus"),
                entities: Vec::new(),
                attendees: Vec::new(),
                account_profile: None,
                max_results: 2,
                mode: RetrievalMode::DirectUserQuery,
                recency_days: None,
            })
            .await
            .unwrap_or_default();
        println!(
            "      slmrs Plugin Descriptor: OK ({} memories recalled in {:.0} ms)",
            hits.len(),
            t_slm.elapsed().as_secs_f64() * 1_000.0
        );
    }

    println!("\nReady for interactive testing! Run: cargo run -p mimir-app -- --open");
    Ok(())
}
