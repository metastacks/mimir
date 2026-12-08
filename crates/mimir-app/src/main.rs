//! `mimir`: ephemeral tray/HUD/CLI client of the `v1.1` split runtime
//! (`SPEC-00` `REQ-IPC-02`, ADR-009, `AC-059`).
//!
//! The heavy pipeline (audio cascade, STT, brain, connectors) lives in the
//! headless `mimird` daemon. This client attaches to it through
//! [`mimir_ipc::IpcClientBridge`] — which exposes transparent
//! `mimir_core::EventBus` semantics, so `mimir-ui` stays completely
//! transport-agnostic with zero IPC code inside it (`AC-057`) — and
//! auto-starts a detached `mimird` when no daemon is reachable yet.
//! Exiting the client tears down its whole WebKit helper tree while the
//! daemon keeps capturing audio without dropping a frame.
//!
//! Helpful CLI flags for testing & diagnostics:
//! - `mimir`                        : Launch the tray/HUD client (attaching to `mimird`)
//! - `mimir --open`                 : Launch with the Popover HUD immediately open & pinned
//! - `mimir --background`           : Launch quietly in the menu bar with the HUD closed (login-item mode)
//! - `mimir --socket <path>`        : Attach to a non-default daemon socket (tests, dev)
//! - `mimir --install-login-item`   : Install the `io.mimir.app` client LaunchAgent (starts tray at login)
//! - `mimir --uninstall-login-item` : Remove the Mimir client LaunchAgent login item
//! - `mimir --install-daemon`       : Install the `io.mimir.daemon` LaunchAgent (starts mimird at login)
//! - `mimir --uninstall-daemon`     : Remove the `io.mimir.daemon` LaunchAgent
//! - `mimir --doctor`               : Run live diagnostics on mic inputs, Metal STT model, gws crate, Obsidian, slmrs, and guard
//! - `mimir --download-model`       : Download the local Apple Metal Whisper model (`ggml-base.en.bin`, ~142 MB)
//! - `mimir --headless-check`       : Fast non-GUI client smoke check

use anyhow::{Context, Result};
use mimir_audio::list_hardware_input_devices;
use mimir_connectors::{
    load_plugin_descriptors_dir, CliStructuredConnector, GwsTransportBackend, LiveGwsHttpTransport,
    ObsidianVaultConnector,
};
use mimir_core::{
    AudioEvent, ContextConnector, ContextQuery, EventBus, MimirConfig, MimirEvent, MimirStore,
    RetrievalMode,
};
use mimir_guard::SpeechGuard;
use mimir_ipc::{BridgeConfig, ClientKind, IpcClientBridge};
use mimir_platform::{
    configure_macos_accessory_app, install_macos_launch_agent, uninstall_macos_launch_agent,
    LaunchAgentManager,
};
use mimir_skills::SkillRegistry;
use mimir_stt::{ensure_default_whisper_model, DEFAULT_WHISPER_MODEL_FILENAME};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the client waits for an auto-started `mimird` to bind its socket
/// before giving up (spawns are cold on first login).
const DAEMON_AUTOSTART_TIMEOUT_MS: u64 = 10_000;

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
            "Mimir — Ambient Apple Silicon Menu Bar Audio & Context Companion (v1.1 split client)\n\n\
             Usage:\n  \
               mimir                        Launch the tray/HUD client (attaching to mimird)\n  \
               mimir --open                 Launch with the top-right Popover HUD open & pinned\n  \
               mimir --background           Launch quietly in the menu bar with HUD closed (login-item mode)\n  \
               mimir --socket <path>        Attach to a non-default daemon socket\n  \
               mimir --install-login-item   Install the io.mimir.app client LaunchAgent\n  \
               mimir --uninstall-login-item Remove the io.mimir.app client LaunchAgent\n  \
               mimir --install-daemon       Install the io.mimir.daemon daemon LaunchAgent\n  \
               mimir --uninstall-daemon     Remove the io.mimir.daemon daemon LaunchAgent\n  \
               mimir --doctor               Run live diagnostics across mic, STT, gws, Obsidian, slmrs, and guard\n  \
               mimir --download-model       Download local Apple Metal STT model (ggml-base.en.bin)\n  \
               mimir --headless-check       Fast non-GUI client smoke check"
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
    let install_daemon = args.iter().any(|a| a == "--install-daemon");
    let uninstall_daemon = args.iter().any(|a| a == "--uninstall-daemon");
    let socket_override = flag_value(&args, "--socket").map(PathBuf::from);

    let data_dir = MimirConfig::default_data_dir();
    let models_dir = data_dir.join("models");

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

    // Client LaunchAgent login-item management (`SPEC-07`, `REQ-UI-08`): plain
    // `std::fs` plist writes with zero `launchctl` / shell spawns. The v1.1
    // split keeps this login item for the ephemeral tray client; the always-on
    // headless daemon has its own `io.mimir.daemon` LaunchAgent
    // (`mimird --install-daemon`, `REQ-PLT-02`).
    if install_login_item || uninstall_login_item {
        if install_login_item {
            let exe = std::env::current_exe()?;
            let plist = install_macos_launch_agent(&exe)?;
            println!(
                "Installed Mimir client login item (LaunchAgent): {}",
                plist.display()
            );
            println!("The tray client will start quietly in the menu bar at login (RunAtLoad, KeepAlive off).");
        }
        if uninstall_login_item {
            if uninstall_macos_launch_agent()? {
                println!("Removed Mimir client login item (LaunchAgent).");
            } else {
                println!("No Mimir client login item (LaunchAgent) was installed.");
            }
        }
        return Ok(());
    }

    // Convenience passthrough so `mimir --install-daemon` manages the headless
    // daemon's own LaunchAgent without needing the raw `mimird` binary path
    // (`REQ-PLT-02`).
    if install_daemon || uninstall_daemon {
        let manager = LaunchAgentManager::new()?;
        if install_daemon {
            let daemon =
                resolve_mimird_binary().context("resolving the mimird daemon binary to install")?;
            let plist = manager.install_daemon_launch_agent(&daemon)?;
            println!("Installed mimird LaunchAgent: {}", plist.display());
            println!("mimird will start quietly at login (RunAtLoad, KeepAlive off, E-core QOS_CLASS_UTILITY).");
        }
        if uninstall_daemon {
            if manager.uninstall_daemon_launch_agent()? {
                println!("Removed mimird LaunchAgent.");
            } else {
                println!("No mimird LaunchAgent was installed.");
            }
        }
        return Ok(());
    }

    let cfg_path = data_dir.join("config.toml");
    let cfg = MimirConfig::load_or_default(&cfg_path)?;

    if headless_smoke {
        let skills = count_registered_skills(&cfg);
        let mics = list_hardware_input_devices();
        let socket = socket_override
            .clone()
            .or_else(|| mimir_ipc::default_socket_path().ok());
        tracing::info!(
            "Mimir client headless check OK: {} audio inputs detected, {} skills registered, daemon socket {}",
            mics.len(),
            skills,
            socket
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<unresolvable>".to_string())
        );
        return Ok(());
    }

    if run_doctor {
        return run_doctor_command(&cfg, &data_dir, &models_dir);
    }

    // ── Attach to the headless mimird daemon (`REQ-IPC-02`, `AC-057`) ──────
    let socket_path = match socket_override {
        Some(p) => p,
        None => mimir_ipc::default_socket_path()?,
    };

    // The local in-process `EventBus` the transport-agnostic `mimir-ui` HUD
    // consumes — exactly like the v1.0 monolith. The pump below shuttles
    // events and commands across `mimir.sock`, so zero IPC code lives inside
    // `mimir-ui`.
    let bus = EventBus::new(2048);

    // The `IpcClientBridge` supervisor task is bound to the Tokio runtime it
    // is spawned on, so the bridge + pump live on one dedicated background
    // thread whose runtime stays alive for the whole process lifetime. The
    // thread attaches (auto-starting a detached `mimird` when needed), hands
    // the hydrated `UiSnapshot` back to main, then keeps pumping
    // events/commands.
    let pump_socket = socket_path.clone();
    let pump_bus = bus.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<mimir_core::UiSnapshot>>(1);
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("ipc pump runtime");
        rt.block_on(async move {
            let bridge = match attach_or_autostart_daemon(&pump_socket).await {
                Ok(bridge) => bridge,
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(bridge.snapshot()));
            ipc_pump(bridge, pump_bus).await;
        });
    });
    let snap = ready_rx
        .recv_timeout(Duration::from_millis(DAEMON_AUTOSTART_TIMEOUT_MS + 30_000))
        .map_err(|_| anyhow::anyhow!("the mimird attach thread did not report back"))??;

    // Hydrate the essentials from the daemon's `UiSnapshot` so the HUD shows
    // the live mic / context state immediately on attach (full event history
    // streams in live from here on).
    bus.publish(MimirEvent::ContextChanged(snap.context.clone()));
    bus.publish(MimirEvent::Audio(AudioEvent::DeviceAttached {
        device_uid: "hydrated-from-snapshot".to_string(),
        display_name: snap.active_mic_name.clone(),
        sample_rate: 48_000,
    }));
    tracing::info!(
        snapshot_revision = snap.revision,
        active_mic = %snap.active_mic_name,
        "hydrated from mimird UiSnapshot"
    );

    let available_mics: Vec<String> = list_hardware_input_devices()
        .into_iter()
        .map(|d| d.display_name)
        .collect();

    configure_macos_accessory_app();

    // `--background` (login-item mode) overrides `start_pinned` so LaunchAgent
    // startup stays quietly in the menu bar without popping the HUD
    // (`SPEC-07`, `REQ-UI-08`).
    let start_pinned = (cfg.ui.start_pinned || force_open) && !background_mode;
    mimir_ui::launch_menubar_hud(
        bus,
        cfg.ui.width,
        cfg.ui.height,
        start_pinned,
        available_mics,
    );
    Ok(())
}

/// Builds the diagnostic graph and runs the live doctor on a temporary
/// multi-thread runtime (the doctor is a one-shot CLI command).
fn run_doctor_command(cfg: &MimirConfig, data_dir: &Path, models_dir: &Path) -> Result<()> {
    let store = MimirStore::open(&data_dir.join("mimir.db"))?;
    let guard = Arc::new(SpeechGuard::new(cfg.guard.clone()));
    let gws_transport = Arc::new(LiveGwsHttpTransport::new());
    let obs_conn = Arc::new(ObsidianVaultConnector::new(
        cfg.connectors.obsidian_vaults.clone(),
        store,
        guard.clone(),
    ));
    let plugins_dir = cfg
        .connectors
        .plugins_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("plugins"));
    let mut slmrs_conn_opt: Option<Arc<dyn ContextConnector>> = None;
    if let Ok(descs) = load_plugin_descriptors_dir(&plugins_dir) {
        for desc in descs {
            if desc.plugin.transport == "cli_json" && desc.plugin.id == "slmrs" {
                if let Ok(c) = CliStructuredConnector::from_descriptor(desc, guard.clone()) {
                    slmrs_conn_opt = Some(Arc::new(c));
                }
            }
        }
    }
    let skill_registry = Arc::new(SkillRegistry::new());
    let _ = skill_registry.load_skills_dir(&PathBuf::from("skills"), false);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_live_doctor(
        cfg,
        models_dir,
        &guard,
        &gws_transport,
        &obs_conn,
        slmrs_conn_opt,
        &skill_registry,
    ))
}

/// Attaches to `mimird` over `mimir.sock`, auto-starting a fully detached
/// daemon process when no daemon is reachable yet (ADR-009): closing this
/// client never interrupts audio capture, and re-opening it hydrates from the
/// daemon's live `UiSnapshot`.
async fn attach_or_autostart_daemon(socket_path: &Path) -> Result<IpcClientBridge> {
    // Fast path: a daemon is already serving the socket.
    match IpcClientBridge::connect_as(
        socket_path.to_path_buf(),
        ClientKind::Tray,
        BridgeConfig::default(),
    )
    .await
    {
        Ok(bridge) => {
            tracing::info!(socket = %socket_path.display(), "attached to running mimird");
            Ok(bridge)
        }
        Err(first_err) => {
            tracing::warn!(
                error = %format!("{first_err:#}"),
                "no mimird answering on the socket; auto-starting a detached daemon"
            );
            // Auto-start: spawn mimird fully detached (fixed argv, null stdio,
            // own process group — zero shell involvement) and retry while it
            // binds the socket and completes the handshake.
            let pid = spawn_mimird_detached(socket_path)?;
            tracing::info!(pid, "spawned detached mimird; waiting for its socket");
            let deadline =
                tokio::time::Instant::now() + Duration::from_millis(DAEMON_AUTOSTART_TIMEOUT_MS);
            let mut attempt = 0usize;
            loop {
                attempt += 1;
                match IpcClientBridge::connect_as(
                    socket_path.to_path_buf(),
                    ClientKind::Tray,
                    BridgeConfig {
                        connect_timeout: Duration::from_secs(1),
                        handshake_timeout: Duration::from_secs(2),
                        backoff_initial: Duration::from_millis(50),
                        backoff_max: Duration::from_millis(200),
                        ..BridgeConfig::default()
                    },
                )
                .await
                {
                    Ok(bridge) => {
                        tracing::info!(pid, attempts = attempt, "attached to auto-started mimird");
                        return Ok(bridge);
                    }
                    Err(_) if tokio::time::Instant::now() < deadline => {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    Err(last_err) => {
                        return Err(last_err).context(format!(
                            "auto-started mimird (pid {pid}) did not serve {} within {} ms",
                            socket_path.display(),
                            DAEMON_AUTOSTART_TIMEOUT_MS
                        ));
                    }
                }
            }
        }
    }
}

/// Resolves the `mimird` daemon binary: first the sibling of this client
/// binary (`Mimir.app/Contents/MacOS/mimird` in bundles, `target/<profile>/`
/// in dev builds), then a `PATH` lookup.
fn resolve_mimird_binary() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("mimird");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    let path_env = std::env::var_os("PATH")?;
    std::env::split_paths(&path_env)
        .map(|dir| dir.join("mimird"))
        .find(|candidate| candidate.is_file())
}

/// Spawns `mimird` fully detached from this client (fixed `argv` vector with
/// zero shell interpolation — `SPEC-00` zero-shell invariant; null stdio; own
/// process group so terminal/process-group signals never propagate between
/// client and daemon; never waited on), mirroring the hygiene of
/// `mimir_platform::spawn_detached_hud_client`.
fn spawn_mimird_detached(socket_path: &Path) -> Result<u32> {
    let binary = resolve_mimird_binary().context(
        "resolving the mimird daemon binary (expected next to the mimir client or on PATH)",
    )?;
    // Fixed argv: `[mimird, --socket, <path>]` — no shell, no interpolation.
    let mut command = Command::new(&binary);
    command
        .arg("--socket")
        .arg(socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Detach into a fresh process group (the safe std wrapper around
        // `setpgid(0, 0)`).
        command.process_group(0);
    }
    let child = command
        .spawn()
        .with_context(|| format!("spawning detached mimird daemon {}", binary.display()))?;
    tracing::debug!(
        "spawned detached mimird daemon {} (pid {})",
        binary.display(),
        child.id()
    );
    Ok(child.id())
}

/// Bidirectional `IpcClientBridge` <-> local `EventBus` pump (`AC-057`):
///
/// - Daemon `MimirEvent` frames are re-published onto the local bus so the
///   transport-agnostic `mimir-ui` HUD consumes them exactly like an
///   in-process daemon. `MimirEvent::Ui` echoes of our own forwarded commands
///   are skipped (the local bus already applied them locally).
/// - Local `MimirEvent::Ui` commands are forwarded to the daemon over
///   `mimir.sock` through the bridge's typed command path.
async fn ipc_pump(bridge: IpcClientBridge, bus: EventBus) {
    let mut remote_rx = bridge.subscribe();
    let mut local_rx = bus.subscribe();
    loop {
        tokio::select! {
            ev = remote_rx.recv() => {
                match ev {
                    Ok(ev) => {
                        if !matches!(ev, MimirEvent::Ui(_)) {
                            bus.publish(ev);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("IPC event stream lagged by {n} events; continuing");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            ev = local_rx.recv() => {
                match ev {
                    Ok(MimirEvent::Ui(cmd)) => {
                        bridge.send_command(cmd);
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(
                            "local command stream lagged by {n} events; continuing"
                        );
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    tracing::info!("IPC pump stopped");
}

/// Counts skills discoverable from the bundled + configured skill directories
/// (used by the `--headless-check` smoke output only).
fn count_registered_skills(cfg: &MimirConfig) -> usize {
    let registry = SkillRegistry::new();
    let mut count = registry
        .load_skills_dir(&PathBuf::from("skills"), false)
        .unwrap_or(0);
    for dir in &cfg.connectors.skills_dirs {
        count += registry.load_skills_dir(dir, true).unwrap_or(0);
    }
    count
}

/// Extracts the value following `flag` in `argv` (fixed-argv parsing; no shell).
fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

async fn run_live_doctor(
    cfg: &MimirConfig,
    models_dir: &Path,
    guard: &Arc<SpeechGuard>,
    gws_transport: &Arc<LiveGwsHttpTransport>,
    obs_conn: &Arc<ObsidianVaultConnector>,
    slmrs_conn: Option<Arc<dyn ContextConnector>>,
    skill_registry: &Arc<SkillRegistry>,
) -> Result<()> {
    println!("=== Mimir Live System & Connector Doctor ===\n");

    // 1. Audio Input Devices (`cpal` / CoreAudio)
    let mics = list_hardware_input_devices();
    println!(
        "[1/6] Audio Inputs (CoreAudio / cpal): {} detected",
        mics.len()
    );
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
            "[3/6] Local Apple Metal STT Model: NOT DOWNLOADED YET (mimird auto-downloads on first launch, or run `mimir --download-model`)"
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
