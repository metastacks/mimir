//! `IpcDaemonHost`: the `0600` Unix-socket daemon side of `mimir-ipc`
//! (`SPEC-00` `REQ-IPC-01`, `ADR-009`, `AC-056`).
//!
//! The host owns three responsibilities:
//!
//! 1. **Socket lifecycle** — bind via [`bind_socket`] with owner-only `0600`
//!    permissions, probe + unlink stale socket files left by dead daemons, and
//!    refuse to displace a live daemon.
//! 2. **Snapshot hydration** — keep a live [`UiSnapshot`] (internal
//!    [`SnapshotReducer`] fold or a pluggable [`SnapshotSource`]) and serve it
//!    to every client immediately after handshake.
//! 3. **Event streaming + command forwarding** — stream `MimirEvent` deltas to
//!    attached clients (strictly gated on `client_count > 0`, mirrored onto
//!    `bus.set_ui_visible`) and forward `UiCommand` frames back onto the
//!    daemon-side [`EventBus`].

use crate::framing::{read_frame, write_payload, MAX_FRAME_BYTES};
use crate::protocol::{ClientFrame, IPC_PROTOCOL_VERSION, ServerFrame};
use crate::snapshot::{SnapshotReducer, SnapshotSource};
use anyhow::{anyhow, bail, Context, Result};
use mimir_core::{EventBus, MimirEvent, UiSnapshot};
use std::collections::HashMap;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, watch};

/// Owner-only permissions required on the daemon socket (`REQ-IPC-01`).
pub const SOCKET_MODE: u32 = 0o600;

/// Handshake deadline for a freshly accepted client.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

/// Per-client outbound frame queue depth before frames start dropping.
const OUTBOUND_QUEUE_DEPTH: usize = 256;

/// Bind the daemon socket at `path`, enforcing the `REQ-IPC-01` contract:
///
/// - parent directories are created as needed;
/// - an existing **live** daemon is never displaced (error instead);
/// - a **stale** socket file (left behind by a dead daemon) is unlinked and
///   rebound, transparently recovering (`AC-056`);
/// - the socket file is chmod'd to `0600` owner-only and the mode is verified
///   after the fact.
pub fn bind_socket(path: &Path) -> Result<UnixListener> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create socket parent dir {}", parent.display()))?;
        }
    }

    if std::fs::symlink_metadata(path).is_ok() {
        ensure_bindable(path)?;
        match probe_live_daemon(path) {
            Ok(()) => bail!(
                "another mimird daemon is already serving {} — refusing to displace it",
                path.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => bail!(
                "socket {} is not accessible (owned by another user?) — refusing to bind",
                path.display()
            ),
            Err(_) => {
                std::fs::remove_file(path)
                    .with_context(|| format!("unlink stale socket file {}", path.display()))?;
                tracing::info!(path = %path.display(), "removed stale mimird socket");
            }
        }
    }

    let listener = UnixListener::bind(path)
        .with_context(|| format!("bind mimird unix socket {}", path.display()))?;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(SOCKET_MODE))
        .with_context(|| format!("chmod {} to 0600", path.display()))?;

    let mode = std::fs::metadata(path)
        .with_context(|| format!("stat socket {}", path.display()))?
        .mode();
    if mode & 0o777 != SOCKET_MODE {
        bail!(
            "socket {} has mode {:o} instead of 0600 — refusing to serve",
            path.display(),
            mode & 0o777
        );
    }

    Ok(listener)
}

/// Reject non-socket files squatting on the socket path (never auto-delete
/// arbitrary files — only stale *socket* files are cleaned up).
fn ensure_bindable(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("stat existing socket path {}", path.display()))?;
    if !meta.file_type().is_socket() {
        bail!(
            "{} exists but is not a unix socket file — remove it manually",
            path.display()
        );
    }
    Ok(())
}

/// Synchronous liveness probe: `Ok(())` means a daemon answered, `Err(_)` means
/// the socket file is stale (or otherwise unusable). AF_UNIX connects are
/// local and effectively immediate, so no explicit timeout is required.
fn probe_live_daemon(path: &Path) -> std::io::Result<()> {
    std::os::unix::net::UnixStream::connect(path).map(|_| ())
}

/// Snapshot source strategy for a daemon host.
enum SourceMode {
    /// Fold every `EventBus` event into an internal [`SnapshotReducer`].
    Internal(Arc<Mutex<SnapshotReducer>>),
    /// Defer to an externally supplied source of truth (e.g. the live HUD
    /// state model adapted by `mimir-app`).
    External(Arc<dyn SnapshotSource>),
}

impl SourceMode {
    fn snapshot(&self) -> UiSnapshot {
        match self {
            Self::Internal(reducer) => lock_unpoisoned(reducer).snapshot().clone(),
            Self::External(source) => source.current_snapshot(),
        }
    }

    fn fold(&self, event: &MimirEvent) {
        if let Self::Internal(reducer) = self {
            lock_unpoisoned(reducer).fold(event);
        }
    }
}

struct DaemonShared {
    bus: EventBus,
    /// Outbound frame queues (pre-serialized wire payloads) per client.
    clients: Mutex<HashMap<u64, mpsc::Sender<Vec<u8>>>>,
    next_client_id: AtomicU64,
    last_ui_visible: AtomicBool,
    shutdown_tx: watch::Sender<bool>,
    /// Kept alive so `shutdown_tx.send` always lands even before `serve`
    /// subscribes (a `watch` send with zero receivers stores nothing).
    _shutdown_rx: watch::Receiver<bool>,
    socket_path: Mutex<Option<PathBuf>>,
}

impl DaemonShared {
    fn client_count(&self) -> usize {
        lock_unpoisoned(&self.clients).len()
    }

    /// Mirror the attached-client count onto `bus.set_ui_visible` (`AC-056`):
    /// with zero clients the daemon-side UI/telemetry pipeline parks.
    fn update_visibility_gate(&self) {
        let visible = self.client_count() > 0;
        let was = self.last_ui_visible.swap(visible, Ordering::AcqRel);
        if was != visible {
            tracing::info!(clients = self.client_count(), visible, "IPC client count changed");
        }
        self.bus.set_ui_visible(visible);
    }

    fn register(&self, client_id: u64, outbound: mpsc::Sender<Vec<u8>>) {
        lock_unpoisoned(&self.clients).insert(client_id, outbound);
        self.update_visibility_gate();
    }

    fn unregister(&self, client_id: u64) {
        lock_unpoisoned(&self.clients).remove(&client_id);
        self.update_visibility_gate();
    }

    fn broadcast_event(&self, wire: Vec<u8>) {
        let senders: Vec<(u64, mpsc::Sender<Vec<u8>>)> = lock_unpoisoned(&self.clients)
            .iter()
            .map(|(id, tx)| (*id, tx.clone()))
            .collect();
        for (client_id, tx) in senders {
            // Drop (rather than block) on a slow client; it can re-sync with
            // `ClientFrame::GetSnapshot`.
            if let Err(mpsc::error::TrySendError::Full(_)) = tx.try_send(wire.clone()) {
                tracing::warn!(client_id, "IPC outbound queue full; dropping event frame");
            }
        }
    }
}

/// Handle used to stop a running [`IpcDaemonHost::serve`] loop.
#[derive(Clone)]
pub struct ShutdownHandle {
    tx: watch::Sender<bool>,
    rx: watch::Receiver<bool>,
}

impl ShutdownHandle {
    /// Request shutdown; the serve loop unwinds and unlinks its socket.
    pub fn shutdown(&self) {
        let _ = self.tx.send(true);
    }

    pub fn is_shutdown(&self) -> bool {
        *self.rx.borrow()
    }
}

/// Daemon-side IPC host (`REQ-IPC-01`, `AC-056`).
///
/// Construct with [`IpcDaemonHost::new`] (internal event-folding reducer) or
/// [`IpcDaemonHost::with_snapshot_source`] (external snapshot source), then
/// run [`IpcDaemonHost::serve`] on the daemon's Tokio runtime. `serve` blocks
/// until [`ShutdownHandle::shutdown`] fires (or the `EventBus` closes) and
/// removes the socket file on exit.
///
/// Cloning shares the same daemon instance (bus, snapshot source, shutdown
/// state) — the intended shape for spawning `serve` onto a Tokio task.
#[derive(Clone)]
pub struct IpcDaemonHost {
    bus: EventBus,
    source: Arc<SourceMode>,
    shared: Arc<DaemonShared>,
}

impl IpcDaemonHost {
    /// Host folding `EventBus` events into an internal [`SnapshotReducer`].
    pub fn new(bus: EventBus) -> Self {
        Self::with_source(
            bus,
            SourceMode::Internal(Arc::new(Mutex::new(SnapshotReducer::new()))),
        )
    }

    /// Host deferring snapshot hydration to an external [`SnapshotSource`]
    /// (bus events still stream to clients; they are simply not folded).
    pub fn with_snapshot_source(bus: EventBus, source: Arc<dyn SnapshotSource + Send + Sync>) -> Self {
        Self::with_source(bus, SourceMode::External(source))
    }

    fn with_source(bus: EventBus, source: SourceMode) -> Self {
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        Self {
            bus: bus.clone(),
            source: Arc::new(source),
            shared: Arc::new(DaemonShared {
                bus,
                clients: Mutex::new(HashMap::new()),
                next_client_id: AtomicU64::new(1),
                last_ui_visible: AtomicBool::new(false),
                shutdown_tx,
                _shutdown_rx,
                socket_path: Mutex::new(None),
            }),
        }
    }

    /// Handle to stop a running `serve` loop from another task.
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        ShutdownHandle {
            tx: self.shared.shutdown_tx.clone(),
            rx: self.shared.shutdown_tx.subscribe(),
        }
    }

    /// Path of the socket currently being served, if any.
    pub fn socket_path(&self) -> Option<PathBuf> {
        lock_unpoisoned(&self.shared.socket_path).clone()
    }

    /// Number of currently attached (fully handshaked) clients.
    pub fn client_count(&self) -> usize {
        self.shared.client_count()
    }

    /// Current snapshot served for hydration (internal fold or external
    /// source). Useful for tests, diagnostics, and `mimir-app` wiring.
    pub fn snapshot(&self) -> UiSnapshot {
        self.source.snapshot()
    }

    /// The daemon-side `EventBus` this host streams and forwards on.
    pub fn bus(&self) -> &EventBus {
        &self.bus
    }

    /// Serve the daemon socket until shutdown. Blocks the calling task.
    ///
    /// Call this *before* wiring event producers so the internal reducer sees
    /// the full event history from daemon startup.
    pub async fn serve(&self, socket_path: impl AsRef<Path>) -> Result<()> {
        let socket_path = socket_path.as_ref();
        // Subscribe before binding so no post-bind event escapes the fold.
        let mut bus_rx = self.bus.subscribe();
        let mut shutdown_rx = self.shared.shutdown_tx.subscribe();
        if *shutdown_rx.borrow() {
            tracing::info!("mimird IPC daemon shutdown requested before serve");
            return Ok(());
        }

        let listener = bind_socket(socket_path)?;
        *lock_unpoisoned(&self.shared.socket_path) = Some(socket_path.to_path_buf());
        tracing::info!(
            path = %socket_path.display(),
            "mimird IPC socket serving (0600, owner-only)"
        );

        let result = self.serve_loop(&listener, &mut bus_rx, &mut shutdown_rx).await;

        self.teardown();
        result
    }

    async fn serve_loop(
        &self,
        listener: &UnixListener,
        bus_rx: &mut broadcast::Receiver<MimirEvent>,
        shutdown_rx: &mut watch::Receiver<bool>,
    ) -> Result<()> {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        tracing::info!("mimird IPC daemon shutting down");
                        return Ok(());
                    }
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => {
                            let client_id =
                                self.shared.next_client_id.fetch_add(1, Ordering::Relaxed);
                            let shared = self.shared.clone();
                            let source = self.source.clone();
                            tokio::spawn(async move {
                                if let Err(e) =
                                    handle_client(shared, source, stream, client_id).await
                                {
                                    tracing::debug!(client_id, reason = %e, "IPC client session ended");
                                }
                            });
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "IPC accept error; backing off");
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    }
                }
                event = bus_rx.recv() => {
                    match event {
                        Ok(event) => self.apply_event(event),
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(skipped, "IPC daemon event stream lagged");
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            tracing::warn!("EventBus closed; stopping IPC daemon");
                            return Ok(());
                        }
                    }
                }
            }
        }
    }

    /// Fold one bus event into the snapshot and (only when clients are
    /// attached) serialize + fan it out as an event frame (`AC-056` gating:
    /// zero clients means zero serialization and zero wire traffic).
    fn apply_event(&self, event: MimirEvent) {
        self.source.fold(&event);

        if self.shared.client_count() == 0 {
            return;
        }
        let frame = ServerFrame::Event { event };
        match serde_json::to_vec(&frame) {
            Ok(wire) => {
                if wire.len() > MAX_FRAME_BYTES {
                    tracing::warn!(bytes = wire.len(), "event frame exceeds cap; dropping");
                    return;
                }
                self.shared.broadcast_event(wire);
            }
            // `AudioEvent::AudioFrameChunk` carries `#[serde(skip)]` PCM and is
            // deliberately not IPC-serializable; skip it instead of killing the
            // daemon.
            Err(e) => {
                tracing::debug!(error = %e, "skipping non-serializable event frame");
            }
        }
    }

    fn teardown(&self) {
        // Wake every client session (they select on the shutdown watch) and
        // drop the visibility gate.
        let _ = self.shared.shutdown_tx.send(true);
        self.shared.bus.set_ui_visible(false);
        let path = lock_unpoisoned(&self.shared.socket_path).take();
        if let Some(path) = path {
            let _ = std::fs::remove_file(&path);
            tracing::info!(path = %path.display(), "mimird IPC socket removed");
        }
    }
}

/// Serialize a daemon frame and queue it on the client's outbound channel.
async fn send_frame(
    outbound: &mpsc::Sender<Vec<u8>>,
    client_id: u64,
    frame: ServerFrame,
) -> Result<()> {
    let wire = serde_json::to_vec(&frame)
        .with_context(|| format!("serialize daemon frame for client {client_id}"))?;
    outbound
        .send(wire)
        .await
        .map_err(|_| anyhow!("client {client_id} outbound writer gone"))
}

/// Per-connection session: handshake, hydration, command forwarding, acks.
async fn handle_client(
    shared: Arc<DaemonShared>,
    source: Arc<SourceMode>,
    stream: UnixStream,
    client_id: u64,
) -> Result<()> {
    let (mut reader, writer) = stream.into_split();

    // --- Handshake: the first frame must be a version-matching Hello. ---
    let hello = tokio::time::timeout(HELLO_TIMEOUT, read_frame::<_, ClientFrame>(&mut reader))
        .await
        .map_err(|_| anyhow!("client {client_id} handshake timed out"))??;
    let ClientFrame::Hello {
        protocol_version,
        client_id: hello_client_id,
        client_kind,
    } = hello
    else {
        return Err(anyhow!("client {client_id} sent a non-Hello first frame"));
    };
    let mut writer = writer;
    if protocol_version != IPC_PROTOCOL_VERSION {
        let bye = ServerFrame::Bye {
            reason: format!(
                "protocol version mismatch: daemon v{IPC_PROTOCOL_VERSION}, client v{protocol_version}"
            ),
        };
        write_payload(&mut writer, &serde_json::to_vec(&bye)?).await?;
        return Err(anyhow!(
            "client {client_id} ({hello_client_id}) protocol mismatch v{protocol_version}"
        ));
    }

    // --- Writer task: single owner of the write half, pure IO. ---
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Vec<u8>>(OUTBOUND_QUEUE_DEPTH);
    let writer_task = tokio::spawn(async move {
        while let Some(wire) = outbound_rx.recv().await {
            if write_payload(&mut writer, &wire).await.is_err() {
                break;
            }
        }
    });

    // --- Hydration + gating ---
    // Register before snapshotting so no live event can slip between snapshot
    // serialization and stream start: events fanned out after registration
    // queue behind the (older) snapshot frame in FIFO order.
    shared.register(client_id, outbound_tx.clone());
    send_frame(
        &outbound_tx,
        client_id,
        ServerFrame::HelloAck {
            protocol_version: IPC_PROTOCOL_VERSION,
            server_version: mimir_core::current_build_info().version_tag(),
        },
    )
    .await?;
    send_frame(
        &outbound_tx,
        client_id,
        ServerFrame::Snapshot {
            snapshot: Box::new(source.snapshot()),
        },
    )
    .await?;
    tracing::debug!(client_id, client = %hello_client_id, kind = ?client_kind, "IPC client attached");

    // --- Read loop: forward UiCommands onto the EventBus, ack them. ---
    let mut shutdown_rx = shared.shutdown_tx.subscribe();
    if *shutdown_rx.borrow() {
        shared.unregister(client_id);
        writer_task.abort();
        let _ = writer_task.await;
        return Ok(());
    }
    let session_result: Result<()> = loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break Ok(());
                }
            }
            frame = read_frame::<_, ClientFrame>(&mut reader) => {
                match frame {
                    Ok(ClientFrame::Command { seq, command }) => {
                        shared.bus.publish(MimirEvent::Ui(command));
                        if send_frame(&outbound_tx, client_id, ServerFrame::Ack { seq }).await.is_err() {
                            break Ok(());
                        }
                    }
                    Ok(ClientFrame::Ping { seq }) => {
                        if send_frame(&outbound_tx, client_id, ServerFrame::Pong { seq }).await.is_err() {
                            break Ok(());
                        }
                    }
                    Ok(ClientFrame::GetSnapshot { seq: _ }) => {
                        if send_frame(
                            &outbound_tx,
                            client_id,
                            ServerFrame::Snapshot {
                                snapshot: Box::new(source.snapshot()),
                            },
                        )
                        .await
                        .is_err()
                        {
                            break Ok(());
                        }
                    }
                    Ok(ClientFrame::Hello { .. }) => {
                        break Err(anyhow!("client {client_id} sent a duplicate Hello"));
                    }
                    Err(e) => {
                        tracing::debug!(client_id, error = %e, "IPC client read stream ended");
                        break Ok(());
                    }
                }
            }
        }
    };

    // --- Cleanup: unregister (drops the visibility gate to 0), stop writer. ---
    shared.unregister(client_id);
    writer_task.abort();
    let _ = writer_task.await;
    tracing::debug!(client_id, "IPC client detached");
    session_result
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ClientKind;
    use crate::testutil::{unique_socket_path, wait_until};
    use mimir_core::{MenuBarState, UiCommand};

    fn spawn_serve(host: &IpcDaemonHost, path: &Path) -> tokio::task::JoinHandle<Result<()>> {
        let host = host.clone();
        let path = path.to_path_buf();
        tokio::spawn(async move { host.serve(&path).await })
    }

    async fn raw_hello(path: &Path, client_id: &str) -> anyhow::Result<(UnixStream, UiSnapshot)> {
        let mut stream = UnixStream::connect(path).await?;
        crate::framing::write_frame(
            &mut stream,
            &ClientFrame::Hello {
                protocol_version: IPC_PROTOCOL_VERSION,
                client_id: client_id.to_string(),
                client_kind: ClientKind::Harness,
            },
        )
        .await?;
        let ack: ServerFrame = crate::framing::read_frame(&mut stream).await?;
        assert!(matches!(ack, ServerFrame::HelloAck { .. }));
        let snapshot = match crate::framing::read_frame(&mut stream).await? {
            ServerFrame::Snapshot { snapshot } => snapshot,
            other => panic!("expected Snapshot, got {other:?}"),
        };
        Ok((stream, *snapshot))
    }

    #[tokio::test]
    async fn socket_enforces_0600_permissions() -> anyhow::Result<()> {
        let path = unique_socket_path();
        let host = IpcDaemonHost::new(EventBus::new(256));
        let serve = spawn_serve(&host, &path);
        assert!(
            wait_until(|| path.exists(), Duration::from_secs(5)).await,
            "socket file must appear"
        );
        let mode = std::fs::metadata(&path)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "socket must be owner-only 0600");

        host.shutdown_handle().shutdown();
        serve.await??;
        assert!(!path.exists(), "socket file must be unlinked on shutdown");
        Ok(())
    }

    #[tokio::test]
    async fn recovers_from_stale_socket_file() -> anyhow::Result<()> {
        let path = unique_socket_path();
        // Leave a genuinely stale socket behind: bind then drop without unlink.
        {
            let _stale = std::os::unix::net::UnixListener::bind(&path)?;
            assert!(path.exists());
        }
        // Sanity: nothing is listening on it anymore.
        assert!(probe_live_daemon(&path).is_err());

        let host = IpcDaemonHost::new(EventBus::new(256));
        let serve = spawn_serve(&host, &path);
        assert!(
            wait_until(|| probe_live_daemon(&path).is_ok(), Duration::from_secs(5)).await,
            "daemon must rebind over the stale socket"
        );
        let _client = raw_hello(&path, "stale-probe").await?;
        host.shutdown_handle().shutdown();
        serve.await??;
        Ok(())
    }

    #[tokio::test]
    async fn second_daemon_never_displaces_live_socket() -> anyhow::Result<()> {
        let path = unique_socket_path();
        let host1 = IpcDaemonHost::new(EventBus::new(256));
        let serve1 = spawn_serve(&host1, &path);
        assert!(wait_until(|| path.exists(), Duration::from_secs(5)).await);

        let host2 = IpcDaemonHost::new(EventBus::new(256));
        let result = host2.serve(&path).await;
        assert!(result.is_err(), "second daemon must refuse to bind");
        assert!(path.exists(), "first daemon's socket must survive");

        host1.shutdown_handle().shutdown();
        serve1.await??;
        Ok(())
    }

    #[tokio::test]
    async fn non_socket_file_is_never_auto_deleted() -> anyhow::Result<()> {
        let path = unique_socket_path();
        std::fs::write(&path, b"not a socket")?;
        let host = IpcDaemonHost::new(EventBus::new(256));
        assert!(host.serve(&path).await.is_err());
        assert_eq!(std::fs::read(&path)?, b"not a socket");
        std::fs::remove_file(&path)?;
        Ok(())
    }

    #[tokio::test]
    async fn handshake_hydrates_snapshot_and_streams_events() -> anyhow::Result<()> {
        let path = unique_socket_path();
        let bus = EventBus::new(256);
        let host = IpcDaemonHost::new(bus.clone());
        let serve = spawn_serve(&host, &path);
        assert!(wait_until(|| path.exists(), Duration::from_secs(5)).await);

        // Publish state before any client attaches; the snapshot fold must be
        // live even with zero clients (hydration, not event replay).
        bus.publish(MimirEvent::MenuBarChanged(MenuBarState::ActiveSpeech));
        assert!(
            wait_until(
                || host.snapshot().menu_bar_state == MenuBarState::ActiveSpeech,
                Duration::from_secs(5)
            )
            .await,
            "internal reducer must fold the event with zero clients attached"
        );

        let (mut client, hydrated) = raw_hello(&path, "raw-1").await?;
        // The hydration snapshot reflects the pre-attach event.
        assert_eq!(hydrated.menu_bar_state, MenuBarState::ActiveSpeech);
        assert!(hydrated.revision >= 1);

        // Live deltas stream to the attached client...
        bus.publish(MimirEvent::MenuBarChanged(MenuBarState::ThinkingOrAction));
        let event: ServerFrame = crate::framing::read_frame(&mut client).await?;
        match event {
            ServerFrame::Event {
                event: MimirEvent::MenuBarChanged(state),
            } => assert_eq!(state, MenuBarState::ThinkingOrAction),
            other => panic!("expected Event, got {other:?}"),
        }

        // ...and UiCommands round-trip back onto the bus with an Ack.
        let mut bus_rx = bus.subscribe();
        crate::framing::write_frame(
            &mut client,
            &ClientFrame::Command {
                seq: 11,
                command: UiCommand::SetPrivacyPause { paused: true },
            },
        )
        .await?;
        let ack: ServerFrame = crate::framing::read_frame(&mut client).await?;
        assert!(matches!(ack, ServerFrame::Ack { seq: 11 }));
        let mut got_command = false;
        for _ in 0..8 {
            match tokio::time::timeout(Duration::from_secs(2), bus_rx.recv()).await {
                Ok(Ok(MimirEvent::Ui(UiCommand::SetPrivacyPause { paused: true }))) => {
                    got_command = true;
                    break;
                }
                Ok(Ok(_)) => continue,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => break,
            }
        }
        assert!(got_command, "forwarded UiCommand must reach bus subscribers");

        host.shutdown_handle().shutdown();
        serve.await??;
        Ok(())
    }

    #[tokio::test]
    async fn client_count_gates_ui_visibility() -> anyhow::Result<()> {
        let path = unique_socket_path();
        let bus = EventBus::new(256);
        let host = IpcDaemonHost::new(bus.clone());
        let serve = spawn_serve(&host, &path);
        assert!(wait_until(|| path.exists(), Duration::from_secs(5)).await);
        assert!(!bus.is_ui_visible(), "zero clients => UI invisible");

        let client = raw_hello(&path, "gate-1").await?;
        assert_eq!(host.client_count(), 1);
        assert!(
            wait_until(|| bus.is_ui_visible(), Duration::from_secs(5)).await,
            "attached client must gate ui_visible on"
        );

        drop(client);
        assert!(
            wait_until(
                || !bus.is_ui_visible() && host.client_count() == 0,
                Duration::from_secs(5)
            )
            .await,
            "disconnect must gate ui_visible off"
        );

        host.shutdown_handle().shutdown();
        serve.await??;
        Ok(())
    }

    #[tokio::test]
    async fn protocol_version_mismatch_gets_bye() -> anyhow::Result<()> {
        let path = unique_socket_path();
        let host = IpcDaemonHost::new(EventBus::new(256));
        let serve = spawn_serve(&host, &path);
        assert!(wait_until(|| path.exists(), Duration::from_secs(5)).await);

        let mut client = UnixStream::connect(&path).await?;
        crate::framing::write_frame(
            &mut client,
            &ClientFrame::Hello {
                protocol_version: IPC_PROTOCOL_VERSION + 7,
                client_id: "old-client".to_string(),
                client_kind: ClientKind::Cli,
            },
        )
        .await?;
        let frame: ServerFrame = crate::framing::read_frame(&mut client).await?;
        match frame {
            ServerFrame::Bye { reason } => assert!(reason.contains("version mismatch")),
            other => panic!("expected Bye, got {other:?}"),
        }
        // The daemon closes the stream right after.
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            crate::framing::read_frame::<_, ServerFrame>(&mut client),
        )
        .await;
        assert!(matches!(res, Ok(Err(_))), "stream must be closed after Bye");

        host.shutdown_handle().shutdown();
        serve.await??;
        Ok(())
    }

    /// An external `SnapshotSource` is served verbatim (no internal folding).
    #[tokio::test]
    async fn external_snapshot_source_is_served_verbatim() -> anyhow::Result<()> {
        struct FixedSource;
        impl SnapshotSource for FixedSource {
            fn current_snapshot(&self) -> UiSnapshot {
                UiSnapshot {
                    menu_bar_state: MenuBarState::PromptWaiting,
                    ..UiSnapshot::default()
                }
            }
        }

        let path = unique_socket_path();
        let bus = EventBus::new(256);
        let host = IpcDaemonHost::with_snapshot_source(bus.clone(), Arc::new(FixedSource));
        let serve = spawn_serve(&host, &path);
        assert!(wait_until(|| path.exists(), Duration::from_secs(5)).await);

        // Even after bus events, the external source stays authoritative.
        bus.publish(MimirEvent::MenuBarChanged(MenuBarState::MicError));
        let mut client = UnixStream::connect(&path).await?;
        crate::framing::write_frame(
            &mut client,
            &ClientFrame::Hello {
                protocol_version: IPC_PROTOCOL_VERSION,
                client_id: "ext-1".to_string(),
                client_kind: ClientKind::Hud,
            },
        )
        .await?;
        let _: ServerFrame = crate::framing::read_frame(&mut client).await?;
        let snapshot: ServerFrame = crate::framing::read_frame(&mut client).await?;
        match snapshot {
            ServerFrame::Snapshot { snapshot } => {
                assert_eq!(snapshot.menu_bar_state, MenuBarState::PromptWaiting)
            }
            other => panic!("expected Snapshot, got {other:?}"),
        }

        host.shutdown_handle().shutdown();
        serve.await??;
        Ok(())
    }
}
