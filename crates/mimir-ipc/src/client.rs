//! `IpcClientBridge`: the client side of `mimir-ipc` (`SPEC-00` `REQ-IPC-02`,
//! `ADR-009`, `AC-057`).
//!
//! The bridge exposes the *same semantics* as an in-process
//! `mimir_core::EventBus` to `mimir-ui`, so the popover HUD, tray stub, and CLI
//! stay completely transport-agnostic:
//!
//! | `EventBus` semantics | `IpcClientBridge` equivalent |
//! |---|---|
//! | `subscribe() -> broadcast::Receiver<MimirEvent>` | [`IpcClientBridge::subscribe`] (daemon `MimirEvent` deltas) |
//! | `publish(MimirEvent::Ui(cmd))` | [`IpcClientBridge::publish`] (forwarded over `mimir.sock`, acked by the daemon) |
//! | initial state | [`IpcClientBridge::snapshot`] hydrated from `UiSnapshot` on attach |
//!
//! The bridge owns one supervisor task that performs the handshake, keeps a
//! dedicated reader task (so frame reads are never cancelled mid-flight),
//! reconnects with capped exponential backoff after daemon restarts (stale
//! socket files are probed and cleaned up daemon-side), and queues commands
//! issued while disconnected so `publish` never blocks or fails spuriously.

use crate::framing::{read_frame, write_frame};
use crate::protocol::{ClientFrame, ClientKind, IPC_PROTOCOL_VERSION, ServerFrame};
use anyhow::{anyhow, bail, Context, Result};
use mimir_core::{MimirEvent, UiCommand, UiSnapshot};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

/// Tuning knobs for [`IpcClientBridge`] (all defaults are production-sane).
#[derive(Clone, Debug)]
pub struct BridgeConfig {
    /// Per-attempt socket connect timeout.
    pub connect_timeout: Duration,
    /// Handshake (Hello/HelloAck/Snapshot) timeout.
    pub handshake_timeout: Duration,
    /// How long `send_command_acked`/`ping`/`request_snapshot` wait.
    pub ack_timeout: Duration,
    /// First reconnect delay after a dropped connection.
    pub backoff_initial: Duration,
    /// Reconnect delay ceiling.
    pub backoff_max: Duration,
    /// Exponential backoff multiplier.
    pub backoff_factor: f64,
    /// Command queue depth while disconnected.
    pub command_capacity: usize,
    /// Local event fan-out capacity for `subscribe`.
    pub event_capacity: usize,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(2),
            handshake_timeout: Duration::from_secs(3),
            ack_timeout: Duration::from_secs(5),
            backoff_initial: Duration::from_millis(100),
            backoff_max: Duration::from_secs(2),
            backoff_factor: 2.0,
            command_capacity: 256,
            event_capacity: 1024,
        }
    }
}

impl BridgeConfig {
    /// Fast reconnect profile for tests and short-lived CLI probes.
    pub fn fast() -> Self {
        Self {
            connect_timeout: Duration::from_secs(1),
            handshake_timeout: Duration::from_secs(1),
            ack_timeout: Duration::from_secs(2),
            backoff_initial: Duration::from_millis(10),
            backoff_max: Duration::from_millis(50),
            backoff_factor: 2.0,
            command_capacity: 64,
            event_capacity: 256,
        }
    }
}

/// What a pending sequenced call is waiting for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PendingKind {
    Command,
    Ping,
    Snapshot,
}

struct PendingCall {
    kind: PendingKind,
    ack: oneshot::Sender<Result<()>>,
}



struct BridgeInner {
    socket_path: PathBuf,
    client_id: String,
    client_kind: ClientKind,
    config: BridgeConfig,
    events: broadcast::Sender<MimirEvent>,
    snapshot: RwLock<UiSnapshot>,
    connected_tx: watch::Sender<bool>,
    /// Kept alive so `connected_tx.send` always lands even with no external
    /// subscriber (a `watch` send with zero receivers stores nothing).
    _connected_rx: watch::Receiver<bool>,
    pending: Mutex<HashMap<u64, PendingCall>>,
    next_seq: AtomicU64,
    shutdown_tx: watch::Sender<bool>,
    /// Kept alive for the same reason as `_connected_rx`.
    _shutdown_rx: watch::Receiver<bool>,
    last_connect_error: Mutex<Option<String>>,
    supervisor: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl BridgeInner {
    fn set_connected(&self, connected: bool) {
        let _ = self.connected_tx.send(connected);
    }

    fn is_connected(&self) -> bool {
        *self.connected_tx.borrow()
    }

    fn set_snapshot(&self, snapshot: UiSnapshot) {
        *lock_write(&self.snapshot) = snapshot;
    }

    fn current_snapshot(&self) -> UiSnapshot {
        lock_write(&self.snapshot).clone()
    }

    fn note_connect_error(&self, error: String) {
        *lock_mutex(&self.last_connect_error) = Some(error);
    }

    fn register_pending(&self, kind: PendingKind) -> (u64, oneshot::Receiver<Result<()>>) {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let (ack_tx, ack_rx) = oneshot::channel();
        lock_mutex(&self.pending).insert(
            seq,
            PendingCall {
                kind,
                ack: ack_tx,
            },
        );
        (seq, ack_rx)
    }

    fn remove_pending(&self, seq: u64) {
        lock_mutex(&self.pending).remove(&seq);
    }

    /// Resolve the pending call for `seq` (Ack/Pong), if still registered.
    fn resolve_pending(&self, seq: u64, result: Result<()>) {
        if let Some(call) = lock_mutex(&self.pending).remove(&seq) {
            let _ = call.ack.send(result);
        }
    }

    /// Resolve every pending `GetSnapshot` call (fresh state just arrived).
    fn resolve_snapshot_pendings(&self) {
        let snapshot_calls: Vec<PendingCall> = {
            let mut pending = lock_mutex(&self.pending);
            let drained: Vec<(u64, PendingCall)> = pending.drain().collect();
            let mut snapshot_calls = Vec::new();
            for (seq, call) in drained {
                if call.kind == PendingKind::Snapshot {
                    snapshot_calls.push(call);
                } else {
                    pending.insert(seq, call);
                }
            }
            snapshot_calls
        };
        for call in snapshot_calls {
            let _ = call.ack.send(Ok(()));
        }
    }

    /// Fail every outstanding sequenced call (connection lost / shutdown).
    fn fail_pending(&self, error: anyhow::Error) {
        let calls: Vec<PendingCall> = lock_mutex(&self.pending).drain().map(|(_, call)| call).collect();
        for call in calls {
            let _ = call.ack.send(Err(anyhow!("{error:#}")));
        }
    }
}

/// Transport-agnostic `EventBus` view over `mimir.sock` for `mimir-ui`
/// (`REQ-IPC-02`, `AC-057`).
pub struct IpcClientBridge {
    inner: Arc<BridgeInner>,
    cmd_tx: mpsc::Sender<ClientFrame>,
}

impl IpcClientBridge {
    /// Attach to the daemon at `socket_path` as a HUD client, waiting until the
    /// handshake completes and the initial `UiSnapshot` is hydrated.
    pub async fn connect(socket_path: impl Into<PathBuf>) -> Result<Self> {
        Self::connect_as(socket_path, ClientKind::Hud, BridgeConfig::default()).await
    }

    /// Attach with an explicit client kind and configuration.
    pub async fn connect_as(
        socket_path: impl Into<PathBuf>,
        client_kind: ClientKind,
        config: BridgeConfig,
    ) -> Result<Self> {
        let bridge = Self::spawn(socket_path, client_kind, config);
        let ready_timeout = bridge.inner.config.connect_timeout
            + bridge.inner.config.handshake_timeout
            + Duration::from_millis(250);
        match bridge.wait_ready(ready_timeout).await {
            Ok(()) => Ok(bridge),
            Err(e) => {
                let _ = bridge.inner.shutdown_tx.send(true);
                let last = lock_mutex(&bridge.inner.last_connect_error).clone();
                Err(e).with_context(|| match last {
                    Some(detail) => format!(
                        "cannot attach to mimird at {} ({detail})",
                        bridge.inner.socket_path.display()
                    ),
                    other => format!(
                        "cannot attach to mimird at {} ({})",
                        bridge.inner.socket_path.display(),
                        other.unwrap_or_default()
                    ),
                })
            }
        }
    }

    /// Spawn the bridge in the background without waiting for the first
    /// connection; use [`IpcClientBridge::wait_ready`] to await hydration.
    /// Useful when the daemon may still be starting up.
    pub fn spawn(socket_path: impl Into<PathBuf>, client_kind: ClientKind, config: BridgeConfig) -> Self {
        let socket_path = socket_path.into();
        let (cmd_tx, cmd_rx) = mpsc::channel(config.command_capacity);
        let (events, _events_rx) = broadcast::channel(config.event_capacity);
        let (connected_tx, _connected_rx) = watch::channel(false);
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        static CLIENT_COUNTER: AtomicU64 = AtomicU64::new(0);
        let client_id = format!(
            "ipc-{}-{}",
            std::process::id(),
            CLIENT_COUNTER.fetch_add(1, Ordering::Relaxed) + 1
        );
        let inner = Arc::new(BridgeInner {
            socket_path: socket_path.clone(),
            client_id: client_id.clone(),
            client_kind,
            config: config.clone(),
            events,
            snapshot: RwLock::new(UiSnapshot::default()),
            connected_tx,
            _connected_rx,
            pending: Mutex::new(HashMap::new()),
            next_seq: AtomicU64::new(0),
            shutdown_tx,
            _shutdown_rx,
            last_connect_error: Mutex::new(None),
            supervisor: Mutex::new(None),
        });

        let supervisor = tokio::spawn({
            let inner = inner.clone();
            async move {
                supervise(inner, cmd_rx).await;
            }
        });
        *lock_mutex(&inner.supervisor) = Some(supervisor);

        Self { inner, cmd_tx }
    }

    /// Wait until the bridge is attached and hydrated (or `timeout` elapses).
    pub async fn wait_ready(&self, timeout: Duration) -> Result<()> {
        if self.inner.is_connected() {
            return Ok(());
        }
        let mut rx = self.inner.connected_tx.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if *rx.borrow() {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                let last = lock_mutex(&self.inner.last_connect_error).clone();
                bail!(
                    "IPC bridge not ready within {timeout:?} (last error: {})",
                    last.unwrap_or_else(|| "none".to_string())
                );
            }
            tokio::time::timeout_at(deadline, rx.changed())
                .await
                .map_err(|_| anyhow!("IPC bridge not ready within {timeout:?}"))??;
        }
    }

    /// `EventBus`-transparent subscription to daemon `MimirEvent` deltas.
    ///
    /// Events emitted between subscriptions are not replayed; call
    /// [`IpcClientBridge::snapshot`] for full state hydration.
    pub fn subscribe(&self) -> broadcast::Receiver<MimirEvent> {
        self.inner.events.subscribe()
    }

    /// `EventBus`-transparent publish: `MimirEvent::Ui` commands are forwarded
    /// onto the daemon `EventBus`; any other event is a client-local concern
    /// and is dropped (returning `0` receivers, mirroring `EventBus::publish`).
    ///
    /// Never blocks: while disconnected the command queues (bounded by
    /// `command_capacity`) and flushes after reconnect.
    pub fn publish(&self, event: MimirEvent) -> usize {
        match event {
            MimirEvent::Ui(command) => self.send_command(command),
            other => {
                tracing::debug!(event = ?other, "IpcClientBridge only forwards Ui events");
                0
            }
        }
    }

    /// Forward a `UiCommand` onto the daemon `EventBus` without waiting for the
    /// daemon's acknowledgement. Returns `1` when queued, `0` on a full/closed
    /// queue (mirroring `EventBus::publish`'s receiver count).
    pub fn send_command(&self, command: UiCommand) -> usize {
        self.enqueue(ClientFrame::Command {
            seq: 0, // un-acked fire-and-forget commands do not consume a seq
            command,
        })
    }

    /// Forward a `UiCommand` and wait for the daemon's `Ack`.
    pub async fn send_command_acked(&self, command: UiCommand) -> Result<()> {
        let (seq, rx) = self.inner.register_pending(PendingKind::Command);
        if self.enqueue(ClientFrame::Command { seq, command }) == 0 {
            self.inner.remove_pending(seq);
            bail!("IPC bridge command queue is full or closed");
        }
        self.await_pending(rx, self.inner.config.ack_timeout, "command ack")
            .await
    }

    /// Round-trip liveness probe returning the measured latency.
    pub async fn ping(&self) -> Result<Duration> {
        let started = std::time::Instant::now();
        let (seq, rx) = self.inner.register_pending(PendingKind::Ping);
        if self.enqueue(ClientFrame::Ping { seq }) == 0 {
            self.inner.remove_pending(seq);
            bail!("IPC bridge command queue is full or closed");
        }
        self.await_pending(rx, self.inner.config.ack_timeout, "ping")
            .await?;
        Ok(started.elapsed())
    }

    /// Ask the daemon for a fresh `UiSnapshot` and return it.
    pub async fn request_snapshot(&self) -> Result<UiSnapshot> {
        let (seq, rx) = self.inner.register_pending(PendingKind::Snapshot);
        if self.enqueue(ClientFrame::GetSnapshot { seq }) == 0 {
            self.inner.remove_pending(seq);
            bail!("IPC bridge command queue is full or closed");
        }
        self.await_pending(rx, self.inner.config.ack_timeout, "snapshot")
            .await?;
        Ok(self.inner.current_snapshot())
    }

    /// The most recently hydrated `UiSnapshot` (updated on attach and on every
    /// daemon `Snapshot` frame).
    pub fn snapshot(&self) -> UiSnapshot {
        self.inner.current_snapshot()
    }

    /// Whether the bridge currently holds a live daemon connection.
    pub fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }

    /// This client's diagnostic id (also sent in the `Hello` handshake).
    pub fn client_id(&self) -> &str {
        &self.inner.client_id
    }

    /// Stop the bridge and wait for its background tasks to wind down.
    pub async fn shutdown(self) {
        let _ = self.inner.shutdown_tx.send(true);
        let supervisor = lock_mutex(&self.inner.supervisor).take();
        if let Some(supervisor) = supervisor {
            let _ = supervisor.await;
        }
        self.inner.fail_pending(anyhow!("IPC bridge shut down"));
    }

    fn enqueue(&self, frame: ClientFrame) -> usize {
        match self.cmd_tx.try_send(frame) {
            Ok(()) => 1,
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!("IPC bridge command queue full; dropping command");
                0
            }
            Err(mpsc::error::TrySendError::Closed(_)) => 0,
        }
    }

    async fn await_pending(
        &self,
        rx: oneshot::Receiver<Result<()>>,
        timeout: Duration,
        what: &str,
    ) -> Result<()> {
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => bail!("{what} dropped without a response (connection lost)"),
            Err(_) => bail!("timed out after {timeout:?} waiting for {what}"),
        }
    }
}

impl Drop for IpcClientBridge {
    fn drop(&mut self) {
        // Best-effort immediate stop; the supervisor also exits once its
        // command channel closes.
        let _ = self.inner.shutdown_tx.send(true);
    }
}

/// Deterministic capped exponential reconnect backoff.
struct ReconnectBackoff {
    attempt: u32,
    initial: Duration,
    max: Duration,
    factor: f64,
}

impl ReconnectBackoff {
    fn new(config: &BridgeConfig) -> Self {
        Self {
            attempt: 0,
            initial: config.backoff_initial,
            max: config.backoff_max,
            factor: config.backoff_factor,
        }
    }

    fn reset(&mut self) {
        self.attempt = 0;
    }

    fn next_delay(&mut self) -> Duration {
        let exp = self.factor.powi(self.attempt as i32);
        self.attempt = self.attempt.saturating_add(1);
        let ms = (self.initial.as_millis() as f64 * exp).round();
        Duration::from_millis(ms.clamp(0.0, self.max.as_millis() as f64 * 1.0) as u64)
    }
}

/// Bridge supervisor: connect -> handshake -> hydrate -> pump commands until
/// the connection drops, then retry with backoff.
async fn supervise(inner: Arc<BridgeInner>, mut cmd_rx: mpsc::Receiver<ClientFrame>) {
    let mut shutdown_rx = inner.shutdown_tx.subscribe();
    let mut backoff = ReconnectBackoff::new(&inner.config);

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        match establish(&inner).await {
            Ok((stream, snapshot)) => {
                inner.set_snapshot(snapshot);
                inner.set_connected(true);
                backoff.reset();
                tracing::debug!(client = %inner.client_id, path = %inner.socket_path.display(), "IPC bridge attached");

                let (reader, mut writer) = stream.into_split();
                let (reader_done_tx, mut reader_done_rx) = oneshot::channel();
                let reader_task =
                    tokio::spawn(read_server_frames(reader, inner.clone(), reader_done_tx));

                // Writer loop: the supervisor owns the write half, so frame
                // writes are strictly ordered and never interleaved.
                loop {
                    tokio::select! {
                        frame = cmd_rx.recv() => {
                            let Some(frame) = frame else { break };
                            if let Err(e) = write_frame(&mut writer, &frame).await {
                                tracing::debug!(error = %e, "IPC bridge write failed; reconnecting");
                                break;
                            }
                        }
                        done = &mut reader_done_rx => {
                            let _ = done;
                            tracing::debug!("IPC bridge reader ended; reconnecting");
                            break;
                        }
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                        }
                    }
                }

                inner.set_connected(false);
                inner.fail_pending(anyhow!("IPC connection lost"));
                reader_task.abort();
                let _ = reader_task.await;
            }
            Err(e) => {
                inner.note_connect_error(format!("{e:#}"));
                tracing::debug!(error = %e, "IPC bridge attach failed; will retry");
            }
        }

        if *shutdown_rx.borrow() {
            break;
        }
        let delay = backoff.next_delay();
        tracing::debug!(delay = ?delay, "IPC bridge reconnect backoff");
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = shutdown_rx.changed() => {}
        }
    }

    inner.set_connected(false);
    inner.fail_pending(anyhow!("IPC bridge shut down"));
    tracing::debug!(client = %inner.client_id, "IPC bridge supervisor stopped");
}

/// Connect, run the Hello handshake, and consume the hydration snapshot.
async fn establish(inner: &BridgeInner) -> Result<(UnixStream, UiSnapshot)> {
    let mut stream = tokio::time::timeout(
        inner.config.connect_timeout,
        UnixStream::connect(&inner.socket_path),
    )
    .await
    .map_err(|_| anyhow!("connect timeout"))?
    .with_context(|| format!("connect to mimird socket {}", inner.socket_path.display()))?;

    write_frame(
        &mut stream,
        &ClientFrame::Hello {
            protocol_version: IPC_PROTOCOL_VERSION,
            client_id: inner.client_id.clone(),
            client_kind: inner.client_kind,
        },
    )
    .await
    .context("send Hello")?;

    let ack = tokio::time::timeout(inner.config.handshake_timeout, read_frame::<_, ServerFrame>(&mut stream))
        .await
        .map_err(|_| anyhow!("HelloAck timeout"))??;
    let ServerFrame::HelloAck {
        protocol_version, ..
    } = ack
    else {
        bail!("expected HelloAck from daemon, got {ack:?}");
    };
    if protocol_version != IPC_PROTOCOL_VERSION {
        bail!(
            "protocol version mismatch: daemon v{protocol_version}, client v{IPC_PROTOCOL_VERSION}"
        );
    }

    let snapshot_frame =
        tokio::time::timeout(inner.config.handshake_timeout, read_frame::<_, ServerFrame>(&mut stream))
            .await
            .map_err(|_| anyhow!("hydration snapshot timeout"))??;
    let ServerFrame::Snapshot { snapshot } = snapshot_frame else {
        bail!("expected hydration Snapshot from daemon, got {snapshot_frame:?}");
    };

    Ok((stream, *snapshot))
}

/// Dedicated reader task: `read_frame` is *not* cancel-safe, so reads live in
/// their own task and dispatch decoded frames onto shared bridge state.
async fn read_server_frames(
    mut reader: tokio::net::unix::OwnedReadHalf,
    inner: Arc<BridgeInner>,
    done: oneshot::Sender<()>,
) {
    loop {
        match read_frame::<_, ServerFrame>(&mut reader).await {
            Ok(ServerFrame::Event { event }) => {
                // No local subscribers is normal (e.g. tray stub); drop quietly.
                let _ = inner.events.send(event);
            }
            Ok(ServerFrame::Snapshot { snapshot }) => {
                inner.set_snapshot(*snapshot);
                inner.resolve_snapshot_pendings();
            }
            Ok(ServerFrame::Ack { seq }) => {
                inner.resolve_pending(seq, Ok(()));
            }
            Ok(ServerFrame::Pong { seq }) => {
                inner.resolve_pending(seq, Ok(()));
            }
            Ok(ServerFrame::HelloAck { .. }) => {
                // Handshake frames are consumed in `establish`; ignore strays.
            }
            Ok(ServerFrame::Bye { reason }) => {
                tracing::warn!(reason, "mimird sent Bye; detaching");
                break;
            }
            Err(e) => {
                tracing::debug!(error = %e, "IPC bridge read stream ended");
                break;
            }
        }
    }
    let _ = done.send(());
}

fn lock_mutex<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_write<T>(rwlock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    rwlock.write().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::IpcDaemonHost;
    use crate::testutil::{unique_socket_path, wait_until};
    use mimir_core::{EventBus, MenuBarState};
    use std::path::Path;

    type ServeHandle = tokio::task::JoinHandle<anyhow::Result<()>>;

    async fn spawn_daemon(bus: &EventBus, path: &Path) -> (IpcDaemonHost, ServeHandle) {
        let host = IpcDaemonHost::new(bus.clone());
        let serve = {
            let host = host.clone();
            let path = path.to_path_buf();
            tokio::spawn(async move { host.serve(&path).await })
        };
        assert!(
            wait_until(|| path.exists(), Duration::from_secs(5)).await,
            "daemon socket must appear"
        );
        (host, serve)
    }

    async fn shutdown_daemon(host: IpcDaemonHost, serve: ServeHandle, path: &Path) {
        host.shutdown_handle().shutdown();
        let result = tokio::time::timeout(Duration::from_secs(5), serve)
            .await
            .expect("serve task must finish")
            .expect("serve task must not panic");
        result.expect("serve must exit cleanly");
        assert!(
            !path.exists(),
            "daemon socket must be removed on shutdown"
        );
    }

    /// Full AC-057 round trip: `MimirEvent` deltas flow daemon -> client and
    /// `UiCommand` dispatches flow client -> daemon, over `mimir.sock`, with
    /// `EventBus`-shaped semantics on the client side.
    #[tokio::test]
    async fn bridge_round_trips_events_and_commands() -> anyhow::Result<()> {
        let path = unique_socket_path();
        let bus = EventBus::new(256);
        let (host, serve) = spawn_daemon(&bus, &path).await;

        let bridge = IpcClientBridge::connect_as(&path, ClientKind::Hud, BridgeConfig::fast())
            .await
            .expect("bridge must attach");
        assert!(bridge.is_connected());
        assert!(!bridge.client_id().is_empty());

        // Events published on the daemon bus stream to bridge subscribers.
        let mut events = bridge.subscribe();
        bus.publish(MimirEvent::MenuBarChanged(MenuBarState::ActiveSpeech));
        let mut got_menu_bar = false;
        for _ in 0..8 {
            match tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
                Ok(Ok(MimirEvent::MenuBarChanged(state))) => {
                    assert_eq!(state, MenuBarState::ActiveSpeech);
                    got_menu_bar = true;
                    break;
                }
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => break,
            }
        }
        assert!(got_menu_bar, "daemon events must reach bridge subscribers");

        // Commands published through the bridge appear on the daemon bus.
        let mut bus_rx = bus.subscribe();
        let queued = bridge.publish(MimirEvent::Ui(UiCommand::SetPrivacyPause { paused: true }));
        assert_eq!(queued, 1, "publish must queue the command");
        let mut got = false;
        for _ in 0..8 {
            match tokio::time::timeout(Duration::from_secs(2), bus_rx.recv()).await {
                Ok(Ok(MimirEvent::Ui(UiCommand::SetPrivacyPause { paused: true }))) => {
                    got = true;
                    break;
                }
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => break,
            }
        }
        assert!(got, "bridge command must reach the daemon bus");

        // Non-Ui events are client-local and are not forwarded.
        assert_eq!(
            bridge.publish(MimirEvent::MenuBarChanged(MenuBarState::MicError)),
            0
        );

        bridge.shutdown().await;
        shutdown_daemon(host, serve, &path).await;
        Ok(())
    }

    /// AC-057 hydration: a bridge attaching after daemon-side activity starts
    /// from the live `UiSnapshot`, not from an empty replay window.
    #[tokio::test]
    async fn bridge_hydrates_from_snapshot_on_attach() -> anyhow::Result<()> {
        let path = unique_socket_path();
        let bus = EventBus::new(256);
        let (host, serve) = spawn_daemon(&bus, &path).await;

        bus.publish(MimirEvent::MenuBarChanged(MenuBarState::InMeetingUnmuted));
        assert!(
            wait_until(
                || host.snapshot().menu_bar_state == MenuBarState::InMeetingUnmuted,
                Duration::from_secs(5)
            )
            .await,
            "daemon must fold the event"
        );

        let bridge = IpcClientBridge::connect_as(&path, ClientKind::Cli, BridgeConfig::fast())
            .await
            .expect("attach after activity");
        assert_eq!(bridge.snapshot().menu_bar_state, MenuBarState::InMeetingUnmuted);

        // Explicit re-hydration also works.
        let fresh = bridge.request_snapshot().await?;
        assert_eq!(fresh.menu_bar_state, MenuBarState::InMeetingUnmuted);

        bridge.shutdown().await;
        shutdown_daemon(host, serve, &path).await;
        Ok(())
    }

    /// AC-057 acks: `send_command_acked` resolves via the daemon's Ack frame
    /// and `ping` measures a full round trip.
    #[tokio::test]
    async fn bridge_acks_and_pings() -> anyhow::Result<()> {
        let path = unique_socket_path();
        let bus = EventBus::new(256);
        let (host, serve) = spawn_daemon(&bus, &path).await;

        let bridge = IpcClientBridge::connect_as(&path, ClientKind::Harness, BridgeConfig::fast())
            .await?;
        bridge
            .send_command_acked(UiCommand::SetPinned { pinned: true })
            .await
            .expect("acked command");
        let rtt = bridge.ping().await.expect("ping round trip");
        assert!(rtt < Duration::from_secs(2), "ping rtt should be tiny: {rtt:?}");

        bridge.shutdown().await;
        shutdown_daemon(host, serve, &path).await;
        Ok(())
    }

    /// AC-057 reconnect: after the daemon restarts (leaving a brief stale
    /// window), the bridge re-attaches with backoff, flushes commands queued
    /// while disconnected, and streams events again.
    #[tokio::test]
    async fn bridge_reconnects_after_daemon_restart() -> anyhow::Result<()> {
        let path = unique_socket_path();
        let bus = EventBus::new(256);
        let (host, serve) = spawn_daemon(&bus, &path).await;

        let bridge =
            IpcClientBridge::connect_as(&path, ClientKind::Tray, BridgeConfig::fast()).await?;
        assert!(bridge.is_connected());
        let mut events = bridge.subscribe();

        // Kill the daemon; the bridge must notice and detach.
        shutdown_daemon(host, serve, &path).await;
        assert!(
            wait_until(|| !bridge.is_connected(), Duration::from_secs(5)).await,
            "bridge must detach when the daemon dies"
        );

        // Commands issued while detached queue transparently. Subscribe the
        // bus *before* publishing so the flush can never race the check.
        let mut bus_rx = bus.subscribe();
        let queued = bridge.publish(MimirEvent::Ui(UiCommand::TriggerPushToTalk));
        assert_eq!(queued, 1, "publish must queue while disconnected");

        // Restart the daemon on the same socket path and bus.
        let (host2, serve2) = spawn_daemon(&bus, &path).await;
        assert!(
            bridge.wait_ready(Duration::from_secs(5)).await.is_ok(),
            "bridge must reconnect with backoff"
        );

        // The queued command flushes through the new connection.
        let mut got = false;
        for _ in 0..8 {
            match tokio::time::timeout(Duration::from_secs(2), bus_rx.recv()).await {
                Ok(Ok(MimirEvent::Ui(UiCommand::TriggerPushToTalk))) => {
                    got = true;
                    break;
                }
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => break,
            }
        }
        assert!(got, "queued command must flush after reconnect");

        // Live streaming works again on the new connection. Note the echo of
        // the flushed command may arrive first — bus subscribers observe
        // published commands too, exactly like an in-process `EventBus`.
        bus.publish(MimirEvent::MenuBarChanged(MenuBarState::PromptWaiting));
        let mut got_menu_bar = false;
        for _ in 0..8 {
            match tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
                Ok(Ok(MimirEvent::MenuBarChanged(state))) => {
                    assert_eq!(state, MenuBarState::PromptWaiting);
                    got_menu_bar = true;
                    break;
                }
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => break,
            }
        }
        assert!(got_menu_bar, "live events must stream after reconnect");

        bridge.shutdown().await;
        shutdown_daemon(host2, serve2, &path).await;
        Ok(())
    }

    /// A lazy bridge spawned before the daemon exists attaches once the daemon
    /// comes up (the "auto-start mimird, then attach" flow of `REQ-IPC-01`).
    #[tokio::test]
    async fn lazy_bridge_attaches_when_daemon_appears() -> anyhow::Result<()> {
        let path = unique_socket_path();
        let bus = EventBus::new(256);

        let bridge = IpcClientBridge::spawn(&path, ClientKind::Hud, BridgeConfig::fast());
        assert!(!bridge.is_connected());

        let (host, serve) = spawn_daemon(&bus, &path).await;
        bridge
            .wait_ready(Duration::from_secs(5))
            .await
            .expect("lazy bridge must attach once the daemon serves");
        assert!(bridge.is_connected());

        bridge.shutdown().await;
        shutdown_daemon(host, serve, &path).await;
        Ok(())
    }

    /// Dropping the bridge is enough to stop its background tasks (Drop fires
    /// the shutdown signal; the daemon also sees the disconnect).
    #[tokio::test]
    async fn dropping_bridge_detaches_cleanly() -> anyhow::Result<()> {
        let path = unique_socket_path();
        let bus = EventBus::new(256);
        let (host, serve) = spawn_daemon(&bus, &path).await;

        let bridge =
            IpcClientBridge::connect_as(&path, ClientKind::Hud, BridgeConfig::fast()).await?;
        let client_id = bridge.client_id().to_string();
        drop(bridge);

        assert!(
            wait_until(
                || host.client_count() == 0 && !bus.is_ui_visible(),
                Duration::from_secs(5)
            )
            .await,
            "daemon must unregister the dropped bridge ({client_id})"
        );

        shutdown_daemon(host, serve, &path).await;
        Ok(())
    }

    /// Backoff grows exponentially and clamps at the configured ceiling.
    #[test]
    fn backoff_is_exponential_and_capped() {
        let mut backoff = ReconnectBackoff::new(&BridgeConfig {
            backoff_initial: Duration::from_millis(100),
            backoff_max: Duration::from_millis(800),
            backoff_factor: 2.0,
            ..BridgeConfig::default()
        });
        assert_eq!(backoff.next_delay(), Duration::from_millis(100));
        assert_eq!(backoff.next_delay(), Duration::from_millis(200));
        assert_eq!(backoff.next_delay(), Duration::from_millis(400));
        assert_eq!(backoff.next_delay(), Duration::from_millis(800));
        assert_eq!(backoff.next_delay(), Duration::from_millis(800));
        backoff.reset();
        assert_eq!(backoff.next_delay(), Duration::from_millis(100));
    }
}
