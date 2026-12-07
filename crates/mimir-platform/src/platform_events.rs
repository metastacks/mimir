//! Interrupt-driven, zero-polling platform event stream (`SPEC-07` `REQ-PLT-01`, `AC-058`).
//!
//! [`PlatformEventStream`] delivers [`SystemMonitorEvent`]s (macOS sleep/wake
//! transitions and hardware input device hot-plug) over a bounded
//! `tokio::sync::mpsc` channel that the host simply `await`s. It replaces the
//! `v1.0` 2-second hardware/power polling ticker of
//! [`SystemPowerAndDeviceMonitor`](crate::SystemPowerAndDeviceMonitor) with pure
//! OS interrupt callbacks, so during idle silence **zero** periodic timers or
//! async tasks wake up:
//!
//! - **macOS** (see [`platform_events::macos_backend`]): native CoreAudio
//!   `AudioObjectAddPropertyListener` callbacks on `kAudioHardwarePropertyDevices`
//!   and `kAudioHardwarePropertyDefaultInputDevice` plus IOKit
//!   `IORegisterForSystemPower` sleep/wake notifications serviced on a dedicated
//!   CoreFoundation run-loop thread.
//! - **Everywhere else** (and whenever native registration fails, or in unit
//!   tests on Linux/CI): a deterministic *channel-driven* backend — the host
//!   injects events through [`PlatformEventHandle`] exactly as the OS callbacks
//!   would, keeping the downstream contract identical on all platforms.

use crate::system_monitor::{DeviceTopologyChange, PowerLifecycleEvent, SystemMonitorEvent};
use std::time::Duration;
use tokio::sync::mpsc;

#[cfg(target_os = "macos")]
mod macos_backend;

#[cfg(target_os = "macos")]
use macos_backend::NativePlatformBackend as NativeBackend;

// On non-macOS platforms the stream is always channel-driven, so the native
// backend slot is an uninhabited-on-purpose unit type.
#[cfg(not(target_os = "macos"))]
type NativeBackend = ();

/// Bounded capacity of the [`PlatformEventStream`] event channel. Generous
/// enough that native OS callback bursts are never dropped, small enough that a
/// stalled consumer cannot pin unbounded memory.
pub const PLATFORM_EVENT_CHANNEL_CAPACITY: usize = 64;

/// The periodic polling interval owned by [`PlatformEventStream`]: **`None`**
/// (`REQ-PLT-01`, `AC-058`). Unlike the `v1.0` 2-second hardware/power tick of
/// [`SystemPowerAndDeviceMonitor`](crate::SystemPowerAndDeviceMonitor), the
/// stream is woken exclusively by OS interrupt callbacks (or host injection on
/// the channel-driven backend) — `0` idle timer wakeups/sec during silence.
pub const PLATFORM_EVENT_POLLING_INTERVAL: Option<Duration> = None;

/// Host-side injection handle of a [`PlatformEventStream`].
///
/// On the channel-driven backend (Linux/CI, tests, or when native registration
/// failed) this is how the host — or a test — feeds events into the stream. On
/// macOS the native CoreAudio/IOKit callbacks push through the exact same
/// handle, so both backends share one delivery path.
#[derive(Clone, Debug)]
pub struct PlatformEventHandle {
    tx: mpsc::Sender<SystemMonitorEvent>,
}

impl PlatformEventHandle {
    /// Delivers `event` into the stream, waiting for channel capacity when the
    /// consumer is slow. Discards silently (with a debug log) if all receivers
    /// were dropped.
    pub async fn send(&self, event: SystemMonitorEvent) {
        if self.tx.send(event).await.is_err() {
            tracing::debug!("PlatformEventStream receiver dropped; discarding platform event");
        }
    }

    /// Non-blocking delivery used from native OS callback threads (which must
    /// never block on an async consumer). Returns `false` — without panicking —
    /// when the channel is full or closed.
    pub fn try_send(&self, event: SystemMonitorEvent) -> bool {
        match self.tx.try_send(event) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!("PlatformEventStream channel full; dropping platform event");
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// Emits [`PowerLifecycleEvent::SystemWoke`] — the system slept and woke, so
    /// the audio worker must rebuild its capture stream even when the input
    /// device list is unchanged (`REQ-UI-07`).
    pub fn notify_system_woke(&self) -> bool {
        self.try_send(SystemMonitorEvent::PowerLifecycle(
            PowerLifecycleEvent::SystemWoke,
        ))
    }

    /// Emits a hardware input device topology change (hot-plug / unplug).
    /// Returns `false` without emitting anything for an empty diff.
    pub fn notify_input_topology(
        &self,
        added_uids: Vec<String>,
        removed_uids: Vec<String>,
    ) -> bool {
        let change = DeviceTopologyChange {
            added_uids,
            removed_uids,
        };
        if change.is_empty() {
            return false;
        }
        self.try_send(SystemMonitorEvent::DeviceTopology(change))
    }

    /// Emits an *empty* [`DeviceTopologyChange`] — a pure "re-reconcile the
    /// microphone now" nudge (no topology delta, but the pinned/fallback/default
    /// `DeviceSelector` policy should re-run, e.g. because the system default
    /// input device changed while the hardware list stayed the same).
    pub fn notify_input_reconcile(&self) -> bool {
        self.try_send(SystemMonitorEvent::DeviceTopology(
            DeviceTopologyChange::default(),
        ))
    }
}

/// Interrupt-driven, zero-polling stream of [`SystemMonitorEvent`]s
/// (`REQ-PLT-01`, `AC-058`).
///
/// The consumer owns the returned `tokio::sync::mpsc::Receiver` and simply
/// `await`s events; **nothing polls on a timer** — see
/// [`Self::POLLING_INTERVAL`]. Events arrive exclusively from:
///
/// 1. native OS interrupt callbacks (CoreAudio property listeners + IOKit
///    sleep/wake hooks on macOS), or
/// 2. host-side injection through [`PlatformEventHandle`] on the deterministic
///    channel-driven backend (Linux/CI, unit tests, embedded hosts).
///
/// ```no_run
/// use mimir_platform::{PlatformEventStream, SystemMonitorEvent};
/// # async fn demo() {
/// let (stream, mut rx) = PlatformEventStream::spawn();
/// assert!(!stream.is_native_backend() || cfg!(target_os = "macos"));
/// while let Some(event) = rx.recv().await {
///     match event {
///         SystemMonitorEvent::PowerLifecycle(_) => { /* rebuild capture stream */ }
///         SystemMonitorEvent::DeviceTopology(change) => { /* re-run mic selector */ }
///     }
/// }
/// # }
/// ```
pub struct PlatformEventStream {
    handle: PlatformEventHandle,
    native: Option<NativeBackend>,
}

impl PlatformEventStream {
    /// The periodic polling interval owned by this stream: **`None`** (`AC-058`).
    ///
    /// Unlike the `v1.0` 2-second hardware/power tick of
    /// [`SystemPowerAndDeviceMonitor`](crate::SystemPowerAndDeviceMonitor), the
    /// stream is woken exclusively by OS interrupt callbacks (or host injection
    /// on the channel-driven backend) — `0` idle timer wakeups/sec during
    /// silence.
    pub const POLLING_INTERVAL: Option<Duration> = PLATFORM_EVENT_POLLING_INTERVAL;

    /// Spawns the platform backend for this stream and returns the stream plus
    /// the receiving end of its event channel.
    ///
    /// On macOS this registers the native CoreAudio property listeners and IOKit
    /// power notifications. On every other platform — and transparently whenever
    /// native registration fails on macOS — the stream falls back to the
    /// deterministic channel-driven backend, where the host injects events via
    /// [`PlatformEventHandle`].
    pub fn spawn() -> (Self, mpsc::Receiver<SystemMonitorEvent>) {
        Self::with_capacity(PLATFORM_EVENT_CHANNEL_CAPACITY)
    }

    /// [`Self::spawn`] with an explicit channel capacity.
    pub fn with_capacity(capacity: usize) -> (Self, mpsc::Receiver<SystemMonitorEvent>) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        let handle = PlatformEventHandle { tx };

        // macOS: native CoreAudio property listeners + IOKit sleep/wake hooks.
        #[cfg(target_os = "macos")]
        let native = match NativeBackend::install(handle.clone()) {
            Ok(backend) => Some(backend),
            Err(err) => {
                tracing::warn!(
                    "native platform event backend unavailable ({}); \
                     falling back to the channel-driven backend",
                    format!("{err:#}")
                );
                None
            }
        };
        // Everywhere else: deterministic channel-driven backend (host injects).
        #[cfg(not(target_os = "macos"))]
        let native: Option<NativeBackend> = None;

        (Self { handle, native }, rx)
    }

    /// Creates a *channel-driven only* stream (no OS hooks are registered): the
    /// deterministic backend used by unit tests, Linux/CI hosts, and any
    /// environment where events are injected explicitly.
    pub fn channel() -> (Self, mpsc::Receiver<SystemMonitorEvent>) {
        Self::channel_with_capacity(PLATFORM_EVENT_CHANNEL_CAPACITY)
    }

    /// [`Self::channel`] with an explicit channel capacity.
    pub fn channel_with_capacity(
        capacity: usize,
    ) -> (Self, mpsc::Receiver<SystemMonitorEvent>) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        (
            Self {
                handle: PlatformEventHandle { tx },
                native: None,
            },
            rx,
        )
    }

    /// The stream's host injection handle (also the path the native macOS
    /// callbacks deliver through).
    pub fn handle(&self) -> &PlatformEventHandle {
        &self.handle
    }

    /// `true` when native OS interrupt callbacks back this stream (macOS);
    /// `false` for the deterministic channel-driven backend.
    pub fn is_native_backend(&self) -> bool {
        self.native.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    const MIC_BOOK: &str = "MacBook Pro Microphone";
    const MIC_OBSBOT: &str = "OBSBOT Meet 4K";

    fn topology_event(added: &[&str], removed: &[&str]) -> SystemMonitorEvent {
        SystemMonitorEvent::DeviceTopology(DeviceTopologyChange {
            added_uids: added.iter().map(|s| s.to_string()).collect(),
            removed_uids: removed.iter().map(|s| s.to_string()).collect(),
        })
    }

    #[tokio::test]
    async fn channel_backend_is_channel_driven() {
        let (stream, rx) = PlatformEventStream::channel();
        assert!(!stream.is_native_backend());
        // The receiving end is the documented consumer surface (`REQ-PLT-01`)
        // and stays usable until dropped.
        drop(rx);
    }

    #[tokio::test]
    async fn injected_events_arrive_in_fifo_order() {
        let (stream, mut rx) = PlatformEventStream::channel();
        let handle = stream.handle();

        assert!(handle.notify_system_woke());
        assert!(handle.notify_input_topology(
            vec![MIC_OBSBOT.to_string()],
            Vec::new()
        ));
        assert!(handle.notify_input_topology(
            Vec::new(),
            vec![MIC_OBSBOT.to_string()]
        ));

        assert_eq!(
            rx.recv().await,
            Some(SystemMonitorEvent::PowerLifecycle(
                PowerLifecycleEvent::SystemWoke
            ))
        );
        assert_eq!(rx.recv().await, Some(topology_event(&[MIC_OBSBOT], &[])));
        assert_eq!(
            rx.recv().await,
            Some(topology_event(&[], &[MIC_OBSBOT]))
        );
        // Nothing else was injected.
        assert!(matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn empty_topology_diff_is_not_emitted() {
        let (stream, mut rx) = PlatformEventStream::channel();
        assert!(!stream.handle().notify_input_topology(Vec::new(), Vec::new()));
        assert!(!stream
            .handle()
            .notify_input_topology(Vec::new(), Vec::new()));
        assert!(matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn reconcile_nudge_carries_empty_topology_change() {
        // A default-input-device change with unchanged hardware emits an empty
        // DeviceTopologyChange: "re-reconcile the microphone now".
        let (stream, mut rx) = PlatformEventStream::channel();
        assert!(stream.handle().notify_input_reconcile());
        assert_eq!(rx.recv().await, Some(topology_event(&[], &[])));
    }

    #[tokio::test]
    async fn idle_stream_emits_nothing_zero_polling() {
        // AC-058: with no OS transitions and no host injections the stream must
        // stay perfectly silent — there is no periodic 2-second polling ticker.
        let (_stream, mut rx) = PlatformEventStream::channel();
        assert_eq!(PlatformEventStream::POLLING_INTERVAL, None);
        let nothing = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await;
        assert!(
            nothing.is_err(),
            "zero-poll stream must not emit events while idle"
        );
    }

    #[tokio::test]
    async fn try_send_never_panics_on_full_or_closed_channel() {
        let (stream, rx) = PlatformEventStream::channel_with_capacity(1);
        let handle = stream.handle();

        // Fill the single slot, then overflow gracefully.
        assert!(handle.notify_system_woke());
        assert!(!handle.notify_system_woke());

        // Closing the receiver turns every send path into a silent no-op.
        drop(rx);
        assert!(!handle.notify_system_woke());
        assert!(!handle.notify_input_reconcile());
        handle.send(topology_event(&[MIC_BOOK], &[])).await;
    }

    #[tokio::test]
    async fn async_send_respects_backpressure() {
        // Capacity 1: the second `send` parks until the first event is consumed.
        let (stream, mut rx) = PlatformEventStream::channel_with_capacity(1);
        let handle = stream.handle().clone();
        handle.send(topology_event(&[MIC_BOOK], &[])).await;
        let sender = tokio::spawn(async move {
            handle.send(topology_event(&[MIC_OBSBOT], &[])).await;
        });
        assert_eq!(rx.recv().await, Some(topology_event(&[MIC_BOOK], &[])));
        sender.await.expect("sender task");
        assert_eq!(rx.recv().await, Some(topology_event(&[MIC_OBSBOT], &[])));
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn spawn_falls_back_to_channel_backend_off_macos() {
        // On Linux/CI `spawn()` transparently provides the channel-driven
        // backend (no CoreAudio/IOKit exists to register).
        let (stream, mut rx) = PlatformEventStream::spawn();
        assert!(!stream.is_native_backend());
        stream.handle().notify_system_woke();
        assert_eq!(
            rx.recv().await,
            Some(SystemMonitorEvent::PowerLifecycle(
                PowerLifecycleEvent::SystemWoke
            ))
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn spawn_registers_native_backend_on_macos() {
        // Smoke test: on macOS `spawn()` must register the native CoreAudio +
        // IOKit callbacks (or log-and-fall-back, never panic).
        let (stream, mut rx) = PlatformEventStream::spawn();
        if stream.is_native_backend() {
            // Native callbacks registered: the stream must still be silent
            // while idle (zero-poll) and the host handle stays usable.
            let nothing = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await;
            assert!(nothing.is_err());
        }
        stream.handle().notify_input_reconcile();
        assert_eq!(rx.recv().await, Some(topology_event(&[], &[])));
    }
}
