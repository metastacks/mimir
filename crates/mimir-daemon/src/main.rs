//! `mimird`: the headless, zero-UI `v1.1` background daemon binary
//! (`SPEC-00` `REQ-IPC-01`, ADR-009, `AC-059`).
//!
//! Helpful CLI flags:
//! - `mimird`                  : Run the daemon (serving `mimir.sock`)
//! - `mimird --headless-check` : Fast non-GUI startup smoke check
//! - `mimird --socket <path>`  : Serve a non-default socket path (tests, dev)
//! - `mimird --install-daemon` : Install the `io.mimir.daemon` LaunchAgent
//!   (`RunAtLoad`, E-core `QOS_CLASS_UTILITY`)
//! - `mimird --uninstall-daemon` : Remove the `io.mimir.daemon` LaunchAgent
//!
//! Zero `mimir-ui` / `dioxus` / WebKit linkage: closing the HUD tears down the
//! entire WebKit helper tree while this process keeps capturing audio.

use anyhow::Result;
use mimir_daemon::DaemonOptions;
use mimir_platform::LaunchAgentManager;
use std::path::PathBuf;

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
            "mimird — Mimir headless daemon (zero-UI, E-core pinned, 0600 Unix-socket IPC)\n\n\
             Usage:\n  \
               mimird                    Run the daemon (serving mimir.sock)\n  \
               mimird --headless-check   Fast non-GUI startup smoke check\n  \
               mimird --socket <path>    Serve a non-default socket path\n  \
               mimird --install-daemon   Install the io.mimir.daemon LaunchAgent (starts at login)\n  \
               mimird --uninstall-daemon Remove the io.mimir.daemon LaunchAgent\n  \
               mimird --set-gemini-key   Save GEMINI_API_KEY from env (or stdin) into OS Keychain"
        );
        return Ok(());
    }

    if args.iter().any(|a| a == "--set-gemini-key") {
        let key = match std::env::var("GEMINI_API_KEY") {
            Ok(v) if !v.trim().is_empty() => v,
            _ => {
                use std::io::Read;
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf
            }
        };
        mimir_brain::GeminiLlmProvider::store_api_key_in_keychain(&key)?;
        println!("Saved Gemini API key to OS Keychain (service: mimir). Restart Mimir to use Gemini in GUI launches.");
        return Ok(());
    }

    let headless_check = args.iter().any(|a| a == "--headless-check");
    let install_daemon = args.iter().any(|a| a == "--install-daemon");
    let uninstall_daemon = args.iter().any(|a| a == "--uninstall-daemon");
    let socket_path = flag_value(&args, "--socket").map(PathBuf::from);

    // Split LaunchAgent management (`REQ-PLT-02`, AC-058): plain `std::fs`
    // plist writes with zero `launchctl` / shell spawns. `launchd` picks the
    // plist up at login (RunAtLoad) and starts this daemon headless; the
    // daemon self-pins to `QOS_CLASS_UTILITY` E-cores at startup.
    if install_daemon || uninstall_daemon {
        let manager = LaunchAgentManager::new()?;
        if install_daemon {
            let exe = std::env::current_exe()?;
            let plist = manager.install_daemon_launch_agent(&exe)?;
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

    mimir_daemon::run(DaemonOptions {
        socket_path,
        headless_check,
    })
}

/// Extracts the value following `flag` in `argv` (fixed-argv parsing; no shell).
fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}
