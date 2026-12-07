//! `v1.1` split `mimird` daemon lifecycle (`SPEC-07` `REQ-PLT-02`, `AC-058`).
//!
//! Mimir `v1.1` splits the single-process MVP binary into a headless, zero
//! AppKit/zero-WebKit `mimird` daemon (`< 20 MB` idle RSS, E-core
//! `QOS_CLASS_UTILITY`) plus an ephemeral attachable tray/HUD client
//! (`ADR-009`). This module owns the platform half of that split:
//!
//! - [`LaunchAgentManager`] writes/removes the split daemon LaunchAgent
//!   (`~/Library/LaunchAgents/io.mimir.daemon.plist`) with plain `std::fs` —
//!   zero `launchctl` invocations, zero shell spawns (the `v1.0`
//!   `io.mimir.app` client login item stays managed by
//!   [`crate::install_macos_launch_agent`]).
//! - [`apply_daemon_efficiency_core_qos`] pins the daemon to Apple Silicon
//!   efficiency cores via `pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0)`.
//! - [`spawn_detached_hud_client`] lets the minimal tray stub spawn the
//!   ephemeral Dioxus HUD process on demand, fully detached, so zero WebKit
//!   helper processes remain resident while the HUD is closed.
//!
//! All file operations are portable `std::fs` calls and the spawn helper uses a
//! fixed `argv` vector, so the unit tests below run identically on Linux and
//! macOS.

use anyhow::{Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};

/// `launchd` label of the headless `mimird` daemon LaunchAgent (`REQ-PLT-02`).
pub const DAEMON_LAUNCH_AGENT_LABEL: &str = "io.mimir.daemon";
/// File name of the `mimird` LaunchAgent plist inside `~/Library/LaunchAgents/`.
pub const DAEMON_LAUNCH_AGENT_PLIST_FILENAME: &str = "io.mimir.daemon.plist";
/// Default argv flag appended when spawning the ephemeral HUD client process
/// (`mimir --open` in the client CLI surface).
pub const HUD_CLIENT_OPEN_FLAG: &str = "--open";

/// Darwin `pthread_set_qos_class_self_np` QoS class of `QOS_CLASS_UTILITY`
/// (Apple Silicon efficiency cores), declared inline so the crate picks up no
/// additional dependencies.
#[cfg(target_os = "macos")]
mod qos_ffi {
    use std::os::raw::c_int;

    /// `qos_class_t` value of `QOS_CLASS_UTILITY` (`0x11`).
    pub const QOS_CLASS_UTILITY: u32 = 0x11;

    #[link(name = "System")]
    extern "C" {
        /// `<pthread/qos.h>`: applies a QoS class (plus a relative priority
        /// within it) to the calling thread; inherited by subsequently created
        /// threads and taken locks.
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: c_int) -> c_int;
    }

    /// Returns the Darwin `kern_return_t`-style status (`0` on success).
    pub unsafe fn set_thread_qos_class_utility() -> c_int {
        pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0)
    }
}

/// Pins the calling thread — and everything it creates — to Apple Silicon
/// efficiency cores via `pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0)`
/// (`REQ-PLT-02`). `mimird` calls this once at startup so its audio cascade and
/// event loops run on E-cores, leaving the P-cores free for user work.
///
/// Returns `true` when the QoS class was applied. On non-Darwin platforms (and
/// when the Darwin call fails) it is a logged no-op returning `false`, so the
/// same daemon startup path is portable across Linux CI and macOS.
pub fn apply_daemon_efficiency_core_qos() -> bool {
    #[cfg(target_os = "macos")]
    {
        let status = unsafe { qos_ffi::set_thread_qos_class_utility() };
        if status != 0 {
            tracing::warn!(
                "pthread_set_qos_class_self_np(QOS_CLASS_UTILITY) failed with status {status}"
            );
            return false;
        }
        tracing::debug!("pinned mimird thread to QOS_CLASS_UTILITY (E-cores)");
        true
    }
    #[cfg(not(target_os = "macos"))]
    {
        // E-core QoS pinning is a Darwin facility; every other platform no-ops.
        false
    }
}

/// Rendered `launchd` knobs of the `mimird` daemon LaunchAgent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonLaunchAgentOptions {
    /// `RunAtLoad`: start `mimird` automatically when the user logs in.
    pub run_at_load: bool,
    /// `KeepAlive`: relaunch `mimird` automatically if it exits while the agent
    /// is loaded. Defaults to `false` — Mimir never fights the user for
    /// survival (matching the `v1.0` `io.mimir.app` login item philosophy).
    pub keep_alive: bool,
}

impl Default for DaemonLaunchAgentOptions {
    fn default() -> Self {
        Self {
            run_at_load: true,
            keep_alive: false,
        }
    }
}

/// `v1.1` split LaunchAgent manager targeting the headless `mimird` daemon
/// (`REQ-PLT-02`).
///
/// Writes and removes `~/Library/LaunchAgents/io.mimir.daemon.plist` via plain
/// `std::fs` (zero `launchctl` / shell spawns): `ProgramArguments` launches the
/// daemon binary, which self-pins to `QOS_CLASS_UTILITY` at startup via
/// [`apply_daemon_efficiency_core_qos`]. The minimal tray client (`< 8 MB`)
/// keeps managing its own `io.mimir.app` login item through
/// [`crate::install_macos_launch_agent`] and spawns the ephemeral HUD on
/// demand via [`spawn_detached_hud_client`].
pub struct LaunchAgentManager {
    home_dir: PathBuf,
}

impl LaunchAgentManager {
    /// Manager against the *real* user home directory.
    pub fn new() -> Result<Self> {
        let home_dir =
            dirs::home_dir().context("resolving home directory for mimird LaunchAgent manager")?;
        Ok(Self::with_home_dir(home_dir))
    }

    /// Manager against an explicit home directory (portable core + unit tests).
    pub fn with_home_dir(home_dir: impl Into<PathBuf>) -> Self {
        Self {
            home_dir: home_dir.into(),
        }
    }

    /// Absolute path of the `mimird` daemon plist beneath the managed home:
    /// `~/Library/LaunchAgents/io.mimir.daemon.plist`.
    pub fn daemon_plist_path(&self) -> PathBuf {
        self.home_dir
            .join("Library")
            .join("LaunchAgents")
            .join(DAEMON_LAUNCH_AGENT_PLIST_FILENAME)
    }

    /// Renders the `mimird` LaunchAgent plist for `daemon_binary` with the given
    /// options. Pure string rendering (no filesystem access), so it is trivially
    /// unit-testable on every platform.
    pub fn render_daemon_plist(
        daemon_binary: &Path,
        options: &DaemonLaunchAgentOptions,
    ) -> String {
        let escaped_binary = crate::login_item::xml_escape(&daemon_binary.to_string_lossy());
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
             \t<key>Label</key>\n\
             \t<string>{DAEMON_LAUNCH_AGENT_LABEL}</string>\n\
             \t<key>ProgramArguments</key>\n\
             \t<array>\n\
             \t\t<string>{escaped_binary}</string>\n\
             \t</array>\n\
             \t<key>RunAtLoad</key>\n\
             \t<{run_at_load}/>\n\
             \t<key>KeepAlive</key>\n\
             \t<{keep_alive}/>\n\
             </dict>\n\
             </plist>\n",
            run_at_load = plist_bool(options.run_at_load),
            keep_alive = plist_bool(options.keep_alive),
        )
    }

    /// Writes the `mimird` LaunchAgent with default options
    /// (`RunAtLoad = true`, `KeepAlive = false`), creating the
    /// `~/Library/LaunchAgents` directory if needed.
    pub fn install_daemon_launch_agent(&self, daemon_binary: &Path) -> Result<PathBuf> {
        self.install_daemon_launch_agent_with_options(
            daemon_binary,
            &DaemonLaunchAgentOptions::default(),
        )
    }

    /// Writes the `mimird` LaunchAgent with explicit options.
    pub fn install_daemon_launch_agent_with_options(
        &self,
        daemon_binary: &Path,
        options: &DaemonLaunchAgentOptions,
    ) -> Result<PathBuf> {
        let plist_path = self.daemon_plist_path();
        if let Some(parent) = plist_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let plist = Self::render_daemon_plist(daemon_binary, options);
        std::fs::write(&plist_path, plist)
            .with_context(|| format!("writing {}", plist_path.display()))?;
        Ok(plist_path)
    }

    /// Removes the `mimird` LaunchAgent plist. Returns `true` when a plist was
    /// removed, `false` when none was installed.
    pub fn uninstall_daemon_launch_agent(&self) -> Result<bool> {
        let plist_path = self.daemon_plist_path();
        if !plist_path.exists() {
            return Ok(false);
        }
        std::fs::remove_file(&plist_path)
            .with_context(|| format!("removing {}", plist_path.display()))?;
        Ok(true)
    }

    /// Whether a `mimird` LaunchAgent plist is currently installed.
    pub fn is_daemon_launch_agent_installed(&self) -> bool {
        self.daemon_plist_path().is_file()
    }
}

/// Renders a plist `<true/>` / `<false/>` literal.
fn plist_bool(value: bool) -> &'static str {
    if value {
        "true"
    } else {
        "false"
    }
}

/// Fixed `argv` vector used to spawn the ephemeral HUD client process:
/// `[client_binary, --open, extra_args...]` — a literal vector with zero shell
/// involvement (`SPEC-00` zero-shell invariant). Paths with spaces or other
/// shell metacharacters stay a single `argv` element.
pub fn hud_client_argv(client_binary: &Path, extra_args: &[&str]) -> Vec<OsString> {
    let mut argv: Vec<OsString> = Vec::with_capacity(2 + extra_args.len());
    argv.push(client_binary.as_os_str().to_os_string());
    argv.push(OsString::from(HUD_CLIENT_OPEN_FLAG));
    argv.extend(extra_args.iter().map(OsString::from));
    argv
}

/// A spawned, fully detached ephemeral HUD client process. The spawner never
/// waits on it (it lives and dies on its own — closing the HUD tears down the
/// whole WebKit helper tree, `AC-059`); the handle exists only for diagnostics
/// and last-resort teardown.
pub struct DetachedHudClient {
    child: Child,
}

impl DetachedHudClient {
    /// Process id of the detached HUD client.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Non-blocking check whether the HUD client has exited yet.
    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        self.child
            .try_wait()
            .with_context(|| "polling detached HUD client exit status")
    }

    /// Force-kills the HUD client process (last-resort teardown helper).
    pub fn kill(&mut self) -> Result<()> {
        self.child
            .kill()
            .with_context(|| "killing detached HUD client process")
    }
}

/// Spawns the ephemeral Dioxus HUD client process fully detached from the
/// calling tray stub (`REQ-PLT-02`), so zero WebKit helper processes remain
/// resident while the HUD is closed:
///
/// - **fixed `argv`** — [`hud_client_argv`]: `[client_binary, --open, extra...]`
///   with zero shell interpolation (no `sh -c`, no string concatenation);
/// - **null stdio** — the HUD never holds the stub's stdin/stdout/stderr open;
/// - **own process group** (Unix `setpgid(0, 0)` via `CommandExt::process_group`)
///   — terminal/process-group signals never propagate between stub and HUD;
/// - **never waited on** — the spawner drops all lifecycle ownership; the HUD
///   client attaches to `mimird` over `mimir.sock`, and exiting it tears down
///   its entire WebKit helper tree.
pub fn spawn_detached_hud_client(
    client_binary: &Path,
    extra_args: &[&str],
) -> Result<DetachedHudClient> {
    let argv = hud_client_argv(client_binary, extra_args);
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Detach into a fresh process group (the safe std wrapper around
        // `setpgid(0, 0)`); no `setsid` fork tricks needed.
        command.process_group(0);
    }
    let child = command
        .spawn()
        .with_context(|| format!("spawning detached HUD client {}", client_binary.display()))?;
    tracing::debug!(
        "spawned detached HUD client {} (pid {})",
        client_binary.display(),
        child.id()
    );
    Ok(DetachedHudClient { child })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_plist_renders_required_launch_agent_keys() {
        let plist = LaunchAgentManager::render_daemon_plist(
            Path::new("/Applications/Mimir.app/Contents/MacOS/mimird"),
            &DaemonLaunchAgentOptions::default(),
        );
        assert!(plist.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(plist.contains("<key>Label</key>"));
        assert!(plist.contains("<string>io.mimir.daemon</string>"));
        assert!(plist.contains("<string>/Applications/Mimir.app/Contents/MacOS/mimird</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert!(plist.contains("<key>KeepAlive</key>\n\t<false/>"));
        assert!(plist.ends_with("</plist>\n"));
        // The split daemon plist must stay clearly distinct from the v1.0
        // client login item (io.mimir.app.plist, `--background`).
        assert!(!plist.contains("io.mimir.app"));
        assert!(!plist.contains("--background"));
    }

    #[test]
    fn daemon_plist_renders_custom_options() {
        let plist = LaunchAgentManager::render_daemon_plist(
            Path::new("/usr/local/bin/mimird"),
            &DaemonLaunchAgentOptions {
                run_at_load: false,
                keep_alive: true,
            },
        );
        assert!(plist.contains("<key>RunAtLoad</key>\n\t<false/>"));
        assert!(plist.contains("<key>KeepAlive</key>\n\t<true/>"));
    }

    #[test]
    fn daemon_plist_escapes_xml_special_characters_in_binary_path() {
        let plist = LaunchAgentManager::render_daemon_plist(
            Path::new("/Users/A & B/mimird<\"tao\">.app"),
            &DaemonLaunchAgentOptions::default(),
        );
        assert!(plist.contains("/Users/A &amp; B/mimird&lt;&quot;tao&quot;&gt;.app"));
        // No raw, unescaped specials from the path may leak into the XML.
        assert!(!plist.contains("A & B"));
        assert!(!plist.contains("mimird<"));
    }

    #[test]
    fn install_and_uninstall_daemon_launch_agent_roundtrip_in_temp_home() {
        let tmp = tempfile::tempdir().unwrap();
        let manager = LaunchAgentManager::with_home_dir(tmp.path());
        let daemon = tmp.path().join("bin").join("mimird");
        std::fs::create_dir_all(daemon.parent().unwrap()).unwrap();
        std::fs::write(&daemon, b"mimird-binary").unwrap();

        // Uninstall before install: nothing to remove.
        assert!(!manager.is_daemon_launch_agent_installed());
        assert!(!manager.uninstall_daemon_launch_agent().unwrap());

        let plist = manager.install_daemon_launch_agent(&daemon).unwrap();
        assert_eq!(
            plist,
            tmp.path()
                .join("Library")
                .join("LaunchAgents")
                .join("io.mimir.daemon.plist")
        );
        let written = std::fs::read_to_string(&plist).unwrap();
        assert_eq!(
            written,
            LaunchAgentManager::render_daemon_plist(&daemon, &DaemonLaunchAgentOptions::default())
        );

        // The client login item (io.mimir.app.plist) is NOT touched by the
        // daemon manager — the v1.1 split keeps both agents independent.
        assert!(!tmp
            .path()
            .join("Library")
            .join("LaunchAgents")
            .join("io.mimir.app.plist")
            .exists());

        // Reinstall with custom options is idempotent and overwrites cleanly.
        manager
            .install_daemon_launch_agent_with_options(
                &daemon,
                &DaemonLaunchAgentOptions {
                    run_at_load: true,
                    keep_alive: true,
                },
            )
            .unwrap();
        assert!(std::fs::read_to_string(&plist)
            .unwrap()
            .contains("<key>KeepAlive</key>\n\t<true/>"));

        assert!(manager.is_daemon_launch_agent_installed());
        assert!(manager.uninstall_daemon_launch_agent().unwrap());
        assert!(!plist.exists());
        assert!(!manager.is_daemon_launch_agent_installed());
        assert!(!manager.uninstall_daemon_launch_agent().unwrap());
    }

    #[test]
    fn install_daemon_launch_agent_creates_missing_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let manager = LaunchAgentManager::with_home_dir(tmp.path());
        assert!(!tmp.path().join("Library").join("LaunchAgents").exists());
        let daemon = tmp.path().join("mimird");
        std::fs::write(&daemon, b"mimird-binary").unwrap();
        let plist = manager.install_daemon_launch_agent(&daemon).unwrap();
        assert!(plist.is_file());
    }

    #[test]
    fn daemon_and_client_login_items_target_distinct_plists() {
        // REQ-PLT-02: the split daemon plist (io.mimir.daemon.plist) must never
        // collide with the v1.0 client login item (io.mimir.app.plist).
        let tmp = tempfile::tempdir().unwrap();
        let manager = LaunchAgentManager::with_home_dir(tmp.path());
        let client_plist = crate::launch_agent_plist_path(tmp.path());
        assert_ne!(manager.daemon_plist_path(), client_plist);
        assert_ne!(DAEMON_LAUNCH_AGENT_PLIST_FILENAME, crate::LAUNCH_AGENT_PLIST_FILENAME);
        assert_ne!(DAEMON_LAUNCH_AGENT_LABEL, crate::LAUNCH_AGENT_LABEL);
    }

    #[test]
    fn efficiency_core_qos_is_a_safe_noop_off_macos() {
        // On Linux/CI the Darwin QoS call is a no-op; on macOS it must succeed
        // without panicking. Either way the daemon startup path stays portable.
        let applied = apply_daemon_efficiency_core_qos();
        #[cfg(not(target_os = "macos"))]
        assert!(!applied);
        let _ = applied;
    }

    #[test]
    fn hud_client_argv_is_a_fixed_vector() {
        let argv = hud_client_argv(Path::new("/Applications/Mimir.app/Contents/MacOS/mimir"), &[]);
        assert_eq!(argv.len(), 2);
        assert_eq!(argv[0], OsString::from("/Applications/Mimir.app/Contents/MacOS/mimir"));
        assert_eq!(argv[1], OsString::from("--open"));

        let argv = hud_client_argv(
            Path::new("/opt/weird path/mimir client"),
            &["--profile", "meeting"],
        );
        assert_eq!(argv.len(), 4);
        // A path full of shell metacharacters stays exactly one argv element —
        // zero shell interpolation by construction (no `sh -c` anywhere).
        assert_eq!(argv[0], OsString::from("/opt/weird path/mimir client"));
        assert_eq!(argv[2], OsString::from("--profile"));
        assert_eq!(argv[3], OsString::from("meeting"));
    }

    #[test]
    fn spawn_detached_hud_client_runs_an_independent_process() {
        // Portable smoke test: spawn a real detached process (one that tolerates
        // the trailing `--open` flag, like the actual HUD client does) and
        // observe it start and exit — all without the spawner waiting on it.
        // `/bin/true` ignores unknown arguments and exits 0.
        let client_binary = Path::new("/bin/true");
        if !client_binary.is_file() {
            // Not every minimal container ships /bin/true; the fixed-argv
            // construction itself is covered exhaustively above.
            return;
        }
        let mut client = spawn_detached_hud_client(client_binary, &[]).unwrap();
        assert!(client.pid() > 0);
        // The detached client is a *different* process from the test runner.
        assert_ne!(client.pid(), std::process::id());
        // It exits on its own (observed via non-blocking try_wait polls).
        let mut exited = None;
        for _ in 0..100 {
            if let Some(status) = client.try_wait().unwrap() {
                exited = Some(status);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let status = exited.expect("detached HUD client should exit on its own");
        assert!(status.success());
    }
}
