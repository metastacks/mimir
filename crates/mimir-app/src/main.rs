//! `mimir`: Background macOS Apple Silicon menu bar daemon & Popover HUD (`SPEC-00`–`SPEC-11`).

use anyhow::Result;
use mimir_actions::PolicyGate;
use mimir_audio::{
    list_hardware_input_devices, resample_mono_to_16k, start_lock_free_mic_stream,
    EnergySpectralVad, SpeechSegmentPipeline,
};
use mimir_brain::{GeminiLlmProvider, LlmRouter, LocalHeuristicLlmProvider, SlidingWindowBrain};
use mimir_connectors::{
    load_plugin_descriptors_dir, CliStructuredConnector, GoogleWorkspaceCrateConnector,
    LiveGwsHttpTransport, McpStreamableHttpConnector, ObsidianVaultConnector,
};
use mimir_core::{
    ActionOrigin, ActionRequest, ContextConnector, ContextProbe, EventBus, GuardEvent, MimirConfig,
    MimirEvent, MimirStore, OpenTarget, TranscriptEvent, UiCommand,
};
use mimir_context::ContextEngine;
use mimir_guard::SpeechGuard;
use mimir_platform::{
    configure_macos_accessory_app, DesktopActionExecutor, GoogleMeetCompanionProbe,
};
use mimir_skills::{SkillRegistry, SkillRunner};
use mimir_stt::{DeterministicLocalSttEngine, SttCoordinator};
use ringbuf::traits::Consumer;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();
    let headless_smoke = args.iter().any(|a| a == "--headless-check");

    let data_dir = MimirConfig::default_data_dir();
    let cfg_path = data_dir.join("config.toml");
    let cfg = MimirConfig::load_or_default(&cfg_path)?;
    let store = MimirStore::open(&data_dir.join("mimir.db"))?;
    let bus = EventBus::new(2048);
    let guard = Arc::new(SpeechGuard::new(cfg.guard.clone()));

    // Build read-only connectors: embedded `google-workspace` crate + Obsidian FTS5 + `plugins/*.toml`.
    let mut connectors: Vec<Arc<dyn ContextConnector>> = Vec::new();
    let gws_conn = Arc::new(GoogleWorkspaceCrateConnector::new(
        cfg.connectors.gws_default_config_dir.clone(),
        cfg.connectors.gws_profiles.clone(),
        Some(data_dir.join("discovery_cache")),
        Arc::new(LiveGwsHttpTransport::new()),
        guard.clone(),
    ));
    connectors.push(gws_conn);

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
        .unwrap_or_else(|| PathBuf::from("plugins"));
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

    // Skills & PolicyGate
    let skill_registry = Arc::new(SkillRegistry::new());
    let _ = skill_registry.load_skills_dir(std::path::Path::new("skills"), false);
    for dir in &cfg.connectors.skills_dirs {
        let _ = skill_registry.load_skills_dir(dir, true);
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

    // Context & Google Meet companion probe
    let meet_probe = GoogleMeetCompanionProbe::new();
    let probes: Vec<Arc<dyn ContextProbe>> = vec![Arc::new(meet_probe.clone())];
    let context_engine = Arc::new(ContextEngine::new(probes, bus.clone()));

    // Tiered LLM router (Gemini with automatic offline local fallback)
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

    let stt_engine = Arc::new(DeterministicLocalSttEngine::new(cfg.stt.engine.clone()));
    let stt = Arc::new(SttCoordinator::new(
        stt_engine,
        guard.clone(),
        store.clone(),
        bus.clone(),
        cfg.stt.custom_vocabulary.clone(),
    ));

    if headless_smoke {
        let mics = list_hardware_input_devices();
        tracing::info!(
            "Mimir headless check OK: {} audio inputs detected, {} skills registered",
            mics.len(),
            skill_registry.compact_catalog().len()
        );
        return Ok(());
    }

    // Configure macOS Accessory policy (`LSUIElement`: hides Dock icon, keeps top-right menu bar icon).
    configure_macos_accessory_app();

    // Spawn background vault indexer & watcher so app launch is instantaneous (< 50 ms).
    let obs_bg = obs_conn.clone();
    std::thread::spawn(move || {
        let _ = obs_bg.index_all_vaults();
        let _watcher = obs_bg.start_watcher().ok();
        // Keep `_watcher` alive for the lifetime of the background daemon.
        loop {
            std::thread::park();
        }
    });

    // Spawn background Tokio runtime driving audio, STT, context fusion, and brain event loops.
    let bg_bus = bus.clone();
    let bg_cfg = cfg.clone();
    let bg_store = store.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        rt.block_on(async move {
            let ws_port = bg_cfg.ui.meet_extension_ws_port;
            tokio::spawn(async move {
                let _ = meet_probe.serve_localhost(ws_port).await;
            });

            // Coordinator event subscriber (routes Final transcripts -> Context -> Brain, UI commands -> Actions).
            let mut rx = bg_bus.subscribe();
            let brain_loop = brain.clone();
            let ctx_loop = context_engine.clone();
            let skills_loop = skill_registry.clone();
            let gate_loop = policy_gate.clone();
            let guard_loop = guard.clone();
            tokio::spawn(async move {
                while let Ok(ev) = rx.recv().await {
                    let now = now_unix_ms();
                    match ev {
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
                            UiCommand::TriggerPushToTalk => {
                                ctx_loop.arm_push_to_talk_hotkey();
                            }
                            UiCommand::ClearSensitiveCooldown => {
                                guard_loop.clear_cooldown();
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

            // Low-frequency quiet-batch & context refresh loop (sleeps cleanly between ticks).
            let brain_tick = brain.clone();
            let ctx_tick = context_engine.clone();
            let skills_tick = skill_registry.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
                loop {
                    interval.tick().await;
                    let now = now_unix_ms();
                    let ctx_snap = ctx_tick.refresh(now).await.unwrap_or_default();
                    let catalog = skills_tick.compact_catalog();
                    let _ = brain_tick.on_quiet_tick(&ctx_snap, &catalog, now).await;
                }
            });

            // Energy-efficient audio capture & VAD segmenter worker (`SPEC-01`).
            let mut pipeline = SpeechSegmentPipeline::new(
                bg_cfg.audio.clone(),
                Some(data_dir.join("audio")),
                Box::new(EnergySpectralVad::default()),
                bg_store,
                bg_bus.clone(),
            );
            let mut guard_rx = bg_bus.subscribe();
            let mut active_stream = start_lock_free_mic_stream(
                bg_cfg.audio.pinned_device_uid.as_deref(),
                64_000,
            )
            .ok();
            let mut scratch = vec![0.0f32; 4096];

            loop {
                while let Ok(ev) = guard_rx.try_recv() {
                    if let MimirEvent::Guard(GuardEvent::ScrubUtteranceAudio { utterance_id }) = ev {
                        let _ = pipeline.scrub_utterance_audio(&utterance_id);
                    }
                }

                // Drop OS stream immediately when Privacy Pause is active (`AC-004`).
                if bg_bus.is_privacy_paused() {
                    if active_stream.is_some() {
                        active_stream = None;
                        bg_bus.publish(MimirEvent::Audio(mimir_core::AudioEvent::CapturePaused {
                            reason: mimir_core::PauseReason::UserPrivacyToggle,
                        }));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    continue;
                } else if active_stream.is_none() {
                    active_stream = start_lock_free_mic_stream(
                        bg_cfg.audio.pinned_device_uid.as_deref(),
                        64_000,
                    )
                    .ok();
                }

                if let Some((ref handle, ref mut cons)) = active_stream {
                    let read_n = cons.pop_slice(&mut scratch);
                    if read_n > 0 {
                        if let Ok(pcm_16k) =
                            resample_mono_to_16k(&scratch[..read_n], handle.sample_rate)
                        {
                            let now = now_unix_ms();
                            if let Ok(completed) = pipeline.push_samples(&pcm_16k, now) {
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

                // Coalesce wakeups (`32 ms` sleep lets Apple Silicon E-cores stay in deep idle C-states).
                tokio::time::sleep(std::time::Duration::from_millis(32)).await;
            }
        });
    });

    mimir_ui::launch_menubar_hud(
        bus,
        cfg.ui.width,
        cfg.ui.height,
        cfg.ui.start_pinned,
    );
    Ok(())
}
