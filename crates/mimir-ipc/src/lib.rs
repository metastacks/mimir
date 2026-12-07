//! `mimir-ipc`: portable `0600` Unix-socket IPC between the headless `mimird`
//! daemon and ephemeral attachable tray/HUD/CLI clients (`SPEC-00`
//! `REQ-IPC-01`/`REQ-IPC-02`, `ADR-009`).
//!
//! Split runtime contract (v1.1):
//!
//! - [`IpcDaemonHost`] runs inside `mimird`. It binds a `0600` owner-only Unix
//!   domain socket (default `~/Library/Application Support/ai.mimir.app/mimir.sock`
//!   on macOS, `$XDG_RUNTIME_DIR/mimir/mimir.sock` elsewhere), recovers from
//!   stale socket files, keeps a live [`mimir_core::UiSnapshot`] for
//!   hydration, streams `MimirEvent` deltas strictly while `client_count > 0`
//!   (mirrored onto `bus.set_ui_visible`), and forwards `UiCommand` frames
//!   back onto the daemon [`mimir_core::EventBus`].
//! - [`IpcClientBridge`] runs inside `mimir` (tray stub, HUD process, CLI) and
//!   exposes the same subscription/command semantics as an in-process
//!   `EventBus`, so `mimir-ui` stays completely transport-agnostic — zero IPC
//!   code inside `mimir-ui` (`AC-057`).
//!
//! Boundary invariants (`SPEC-00` §4): this crate depends only on
//! `mimir-core` plus `tokio`/`serde`/`serde_json`/`anyhow`/`tracing` — no UI,
//! GUI, or OS-framework crates. It targets the Unix family (macOS, Linux,
//! Android); Windows is not a Mimir target platform.

pub mod client;
pub mod daemon;
pub mod framing;
pub mod protocol;
pub mod snapshot;

pub use client::{BridgeConfig, IpcClientBridge};
pub use daemon::{bind_socket, IpcDaemonHost, ShutdownHandle, SOCKET_MODE};
pub use framing::{read_frame, write_frame, write_payload, MAX_FRAME_BYTES};
pub use protocol::{ClientFrame, ClientKind, IPC_PROTOCOL_VERSION, ServerFrame};
pub use snapshot::{SnapshotLimits, SnapshotReducer, SnapshotSource};

use anyhow::{Context, Result};
use std::path::PathBuf;

/// Environment variable overriding the daemon socket path (used by tests,
/// multi-instance dev setups, and the `mimir` CLI `--socket` passthrough).
pub const IPC_SOCKET_ENV: &str = "MIMIR_IPC_SOCK";

/// Default `mimird` socket path (`REQ-IPC-01`).
///
/// Resolution order:
/// 1. `$MIMIR_IPC_SOCK` if set;
/// 2. `~/Library/Application Support/ai.mimir.app/mimir.sock` on macOS;
/// 3. `$XDG_RUNTIME_DIR/mimir/mimir.sock` on other Unix platforms;
/// 4. `~/.mimir/mimir.sock` as a last resort.
pub fn default_socket_path() -> Result<PathBuf> {
    if let Some(overridden) = std::env::var_os(IPC_SOCKET_ENV) {
        if !overridden.is_empty() {
            return Ok(PathBuf::from(overridden));
        }
    }
    let home = home_dir().context("cannot resolve the user home directory for the IPC socket")?;
    if cfg!(target_os = "macos") {
        return Ok(home.join("Library/Application Support/ai.mimir.app/mimir.sock"));
    }
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        if !runtime_dir.is_empty() {
            return Ok(PathBuf::from(runtime_dir).join("mimir").join("mimir.sock"));
        }
    }
    Ok(home.join(".mimir").join("mimir.sock"))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
pub(crate) mod testutil {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    static SOCKET_COUNTER: AtomicU32 = AtomicU32::new(0);

    /// Unique per-process socket path under the system temp dir.
    pub fn unique_socket_path() -> PathBuf {
        let n = SOCKET_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
        std::env::temp_dir().join(format!(
            "mimir-ipc-test-{}-{}.sock",
            std::process::id(),
            n
        ))
    }

    /// Poll `predicate` every 10 ms until it holds or `timeout` elapses.
    /// Returns the final predicate value.
    pub async fn wait_until<F>(mut predicate: F, timeout: Duration) -> bool
    where
        F: FnMut() -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if predicate() {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return predicate();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_socket_path_resolution() {
        // 1. An explicit `$MIMIR_IPC_SOCK` override always wins.
        {
            let _guard = EnvGuard::set(IPC_SOCKET_ENV, "/tmp/mimir-env-override.sock");
            let path = default_socket_path().expect("env override wins");
            assert_eq!(path, PathBuf::from("/tmp/mimir-env-override.sock"));
        }
        // 2. Without it, resolution falls back to a per-user default that
        //    always ends in `mimir.sock`.
        {
            let _guard = EnvGuard::remove(IPC_SOCKET_ENV);
            let path = default_socket_path().expect("home fallback resolves");
            assert!(path.to_string_lossy().contains("mimir.sock"));
        }
    }

    /// Sets/removes an env var and restores the previous value on drop.
    struct EnvGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }

        fn remove(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}
