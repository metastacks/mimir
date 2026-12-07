//! System power lifecycle & hardware input topology monitoring (`SPEC-07`, `REQ-UI-07`).
//!
//! Mimir runs for weeks on laptops that sleep, wake, dock, and re-plug USB microphones.
//! This module detects both transitions from a cheap periodic tick so the audio worker
//! can cleanly re-attach the desired microphone without any user interaction. All logic
//! is pure and portable — the unit tests below run identically on Linux and macOS.
//!
//! `v1.1` note (`REQ-PLT-01`, `AC-058`): the headless `mimird` daemon replaces this
//! 2-second periodic tick with the interrupt-driven
//! [`PlatformEventStream`](crate::PlatformEventStream) backed by native CoreAudio
//! property listeners and IOKit sleep/wake notifications on macOS (and a
//! deterministic channel-driven backend elsewhere), reusing the same
//! [`SystemMonitorEvent`] contract and the [`diff_input_device_uids`] helper below.

use std::collections::BTreeSet;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Monotonic-vs-wall-clock gap (in ms) above which a tick reports that the system
/// slept and woke (`REQ-UI-07`).
///
/// Both `mach_absolute_time` (macOS) and `CLOCK_MONOTONIC` (Linux) freeze while the
/// system is suspended, while the wall clock keeps advancing — so even a short sleep
/// shows up as a large positive gap, far above normal scheduler jitter and small NTP
/// corrections.
pub const SLEEP_WAKE_GAP_THRESHOLD_MS: i64 = 4_000;

/// Power lifecycle transitions detected by [`SystemPowerAndDeviceMonitor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerLifecycleEvent {
    /// The system slept and woke between two monitor ticks: the wall clock jumped
    /// ahead of the monotonic clock by more than [`SLEEP_WAKE_GAP_THRESHOLD_MS`].
    SystemWoke,
}

/// Hardware input device topology change detected between two monitor ticks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceTopologyChange {
    /// Input device UIDs that appeared since the previous tick (sorted).
    pub added_uids: Vec<String>,
    /// Input device UIDs that disappeared since the previous tick (sorted).
    pub removed_uids: Vec<String>,
}

impl DeviceTopologyChange {
    pub fn is_empty(&self) -> bool {
        self.added_uids.is_empty() && self.removed_uids.is_empty()
    }
}

/// Events emitted by a single [`SystemPowerAndDeviceMonitor`] tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SystemMonitorEvent {
    PowerLifecycle(PowerLifecycleEvent),
    /// Input device topology change. An **empty** `DeviceTopologyChange` (no
    /// added/removed UIDs) is emitted by the interrupt-driven
    /// [`PlatformEventStream`](crate::PlatformEventStream) when the system
    /// *default input device* changed without a topology delta — a pure
    /// "re-reconcile the microphone now" nudge for the audio worker.
    DeviceTopology(DeviceTopologyChange),
}

/// Diffs two hardware input device UID sets into a [`DeviceTopologyChange`]
/// (`added_uids` / `removed_uids` are sorted and duplicate-free). Shared by the
/// periodic [`SystemPowerAndDeviceMonitor::observe`] tick and the interrupt-driven
/// native OS callbacks of [`PlatformEventStream`](crate::PlatformEventStream)
/// (`REQ-PLT-01`), so both backends compute identical topology deltas.
pub fn diff_input_device_uids(
    previous: &BTreeSet<String>,
    current: &BTreeSet<String>,
) -> DeviceTopologyChange {
    DeviceTopologyChange {
        added_uids: current.difference(previous).cloned().collect(),
        removed_uids: previous.difference(current).cloned().collect(),
    }
}

/// Detects macOS sleep/wake transitions and hardware input device hot-plug events
/// from a periodic tick, so the audio worker can re-attach the desired microphone
/// after the system wakes or a USB mic (e.g. an `OBSBOT`) is unplugged/replugged
/// (`SPEC-07`, `REQ-UI-07`).
///
/// Sleep/wake detection compares elapsed wall-clock time against elapsed
/// *monotonic* time between two ticks: monotonic clocks freeze while the OS sleeps,
/// so a gap of more than [`SLEEP_WAKE_GAP_THRESHOLD_MS`] means the machine slept and
/// woke (`PowerLifecycleEvent::SystemWoke`). Device topology tracking diffs the
/// hardware input UID list between ticks (`DeviceTopologyChange`).
pub struct SystemPowerAndDeviceMonitor {
    sleep_gap_threshold_ms: i64,
    last_wall_ms: Option<i64>,
    last_monotonic_ms: Option<i64>,
    last_device_uids: Option<BTreeSet<String>>,
    monotonic_anchor: Instant,
}

impl SystemPowerAndDeviceMonitor {
    pub fn new() -> Self {
        Self::with_sleep_gap_threshold_ms(SLEEP_WAKE_GAP_THRESHOLD_MS)
    }

    /// Creates a monitor with a custom sleep/wake gap threshold (test hook).
    pub fn with_sleep_gap_threshold_ms(sleep_gap_threshold_ms: i64) -> Self {
        Self {
            sleep_gap_threshold_ms,
            last_wall_ms: None,
            last_monotonic_ms: None,
            last_device_uids: None,
            monotonic_anchor: Instant::now(),
        }
    }

    /// Observes one periodic tick using the real system clocks and the current
    /// hardware input device UID list (e.g. from
    /// `mimir_audio::list_hardware_input_devices`).
    pub fn tick(&mut self, device_uids: &[String]) -> Vec<SystemMonitorEvent> {
        let now_wall_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let now_monotonic_ms = self.monotonic_anchor.elapsed().as_millis() as i64;
        self.observe(now_wall_ms, now_monotonic_ms, device_uids)
    }

    /// Clock-injected core observation, so sleep/wake and hot-plug logic is unit
    /// testable on both Linux and macOS without actually suspending the machine.
    pub fn observe(
        &mut self,
        now_wall_ms: i64,
        now_monotonic_ms: i64,
        device_uids: &[String],
    ) -> Vec<SystemMonitorEvent> {
        let mut events = Vec::new();

        // Sleep/wake: the wall clock ran ahead of the (frozen-while-asleep) monotonic
        // clock by more than the threshold across this tick.
        if let (Some(prev_wall_ms), Some(prev_monotonic_ms)) =
            (self.last_wall_ms, self.last_monotonic_ms)
        {
            let wall_delta_ms = now_wall_ms.saturating_sub(prev_wall_ms);
            let monotonic_delta_ms = now_monotonic_ms.saturating_sub(prev_monotonic_ms);
            let sleep_gap_ms = wall_delta_ms.saturating_sub(monotonic_delta_ms);
            if sleep_gap_ms > self.sleep_gap_threshold_ms {
                events.push(SystemMonitorEvent::PowerLifecycle(
                    PowerLifecycleEvent::SystemWoke,
                ));
            }
        }

        // Input topology: diff the device UID set against the previous tick.
        let current_uids: BTreeSet<String> = device_uids.iter().cloned().collect();
        if let Some(prev_uids) = &self.last_device_uids {
            let change = diff_input_device_uids(prev_uids, &current_uids);
            if !change.is_empty() {
                events.push(SystemMonitorEvent::DeviceTopology(change));
            }
        }

        self.last_wall_ms = Some(now_wall_ms);
        self.last_monotonic_ms = Some(now_monotonic_ms);
        self.last_device_uids = Some(current_uids);
        events
    }
}

impl Default for SystemPowerAndDeviceMonitor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIC_BOOK: &str = "MacBook Pro Microphone";
    const MIC_OBSBOT: &str = "OBSBOT Meet 4K";

    fn uids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn first_tick_only_establishes_baseline() {
        let mut mon = SystemPowerAndDeviceMonitor::new();
        // No prior tick exists, so even wild clock values emit nothing.
        assert!(mon.observe(500_000_000, 900_000, &uids(&[MIC_BOOK])).is_empty());
    }

    #[test]
    fn steady_ticks_emit_no_events() {
        let mut mon = SystemPowerAndDeviceMonitor::new();
        let devs = uids(&[MIC_BOOK]);
        assert!(mon.observe(1_000_000, 2_000, &devs).is_empty());
        // Normal 2 s tick: both clocks advance together -> quiet.
        assert!(mon.observe(1_002_000, 4_000, &devs).is_empty());
        assert!(mon.observe(1_004_000, 6_000, &devs).is_empty());
    }

    #[test]
    fn wake_detected_when_wall_clock_leaps_ahead_of_monotonic() {
        let mut mon = SystemPowerAndDeviceMonitor::new();
        let devs = uids(&[MIC_BOOK]);
        assert!(mon.observe(1_000_000, 2_000, &devs).is_empty());
        // macOS slept ~35 s: the wall clock advanced ~37 s while the monotonic clock
        // (mach_absolute_time / CLOCK_MONOTONIC) stayed frozen -> SystemWoke.
        let events = mon.observe(1_037_002, 4_000, &devs);
        assert_eq!(
            events,
            vec![SystemMonitorEvent::PowerLifecycle(
                PowerLifecycleEvent::SystemWoke
            )]
        );
        // Steady again after the wake -> no repeated events.
        assert!(mon.observe(1_039_000, 6_000, &devs).is_empty());
    }

    #[test]
    fn wake_threshold_is_strictly_greater_than_four_seconds() {
        let mut mon = SystemPowerAndDeviceMonitor::new();
        let devs = uids(&[MIC_BOOK]);
        mon.observe(0, 0, &devs);
        // Gap of exactly 4_000 ms stays below the strict `>` threshold.
        assert!(mon.observe(6_000, 2_000, &devs).is_empty());
        // Gap of 4_001 ms -> SystemWoke.
        let events = mon.observe(12_001, 4_000, &devs);
        assert_eq!(
            events,
            vec![SystemMonitorEvent::PowerLifecycle(
                PowerLifecycleEvent::SystemWoke
            )]
        );
    }

    #[test]
    fn no_wake_when_monotonic_leads_wall_clock() {
        // Clock stepped backwards (NTP) or heavy scheduler jitter: never a wake.
        let mut mon = SystemPowerAndDeviceMonitor::new();
        let devs = uids(&[MIC_BOOK]);
        mon.observe(10_000_000, 0, &devs);
        assert!(mon.observe(10_000_002, 30_000, &devs).is_empty());
    }

    #[test]
    fn tracks_usb_mic_hot_plug_topology() {
        let mut mon = SystemPowerAndDeviceMonitor::new();
        mon.observe(0, 0, &uids(&[MIC_BOOK]));

        // Plug in the OBSBOT USB mic.
        assert_eq!(
            mon.observe(2_000, 2_000, &uids(&[MIC_BOOK, MIC_OBSBOT])),
            vec![SystemMonitorEvent::DeviceTopology(DeviceTopologyChange {
                added_uids: vec![MIC_OBSBOT.to_string()],
                removed_uids: Vec::new(),
            })]
        );

        // Unplug it again.
        assert_eq!(
            mon.observe(4_000, 4_000, &uids(&[MIC_BOOK])),
            vec![SystemMonitorEvent::DeviceTopology(DeviceTopologyChange {
                added_uids: Vec::new(),
                removed_uids: vec![MIC_OBSBOT.to_string()],
            })]
        );

        // Replug it.
        assert_eq!(
            mon.observe(6_000, 6_000, &uids(&[MIC_BOOK, MIC_OBSBOT])),
            vec![SystemMonitorEvent::DeviceTopology(DeviceTopologyChange {
                added_uids: vec![MIC_OBSBOT.to_string()],
                removed_uids: Vec::new(),
            })]
        );

        // Unchanged list -> quiet.
        assert!(mon
            .observe(8_000, 8_000, &uids(&[MIC_BOOK, MIC_OBSBOT]))
            .is_empty());
    }

    #[test]
    fn wake_and_topology_change_can_coexist_in_one_tick() {
        // OBSBOT unplugged *while* the laptop slept: both events fire in one tick.
        let mut mon = SystemPowerAndDeviceMonitor::new();
        mon.observe(0, 0, &uids(&[MIC_BOOK, MIC_OBSBOT]));
        let events = mon.observe(37_000, 2_000, &uids(&[MIC_BOOK]));
        assert_eq!(events.len(), 2);
        assert!(events.contains(&SystemMonitorEvent::PowerLifecycle(
            PowerLifecycleEvent::SystemWoke
        )));
        assert!(events.contains(&SystemMonitorEvent::DeviceTopology(
            DeviceTopologyChange {
                added_uids: Vec::new(),
                removed_uids: vec![MIC_OBSBOT.to_string()],
            }
        )));
    }

    #[test]
    fn device_enumeration_order_does_not_matter() {
        let mut mon = SystemPowerAndDeviceMonitor::new();
        mon.observe(0, 0, &uids(&[MIC_BOOK, MIC_OBSBOT]));
        // Same set, different enumeration order -> no change.
        assert!(mon
            .observe(2_000, 2_000, &uids(&[MIC_OBSBOT, MIC_BOOK]))
            .is_empty());
    }

    #[test]
    fn real_clock_tick_runs_quietly_on_steady_devices() {
        // Portable smoke test of the real-clock `tick` path on Linux & macOS.
        let mut mon = SystemPowerAndDeviceMonitor::new();
        let devs = uids(&[MIC_BOOK]);
        assert!(mon.tick(&devs).is_empty());
        assert!(mon.tick(&devs).is_empty());
    }

    #[test]
    fn diff_input_device_uids_is_sorted_and_minimal() {
        let prev: BTreeSet<String> = uids(&[MIC_BOOK, MIC_OBSBOT])
            .into_iter()
            .chain(std::iter::once("Yeti USB".to_string()))
            .collect();
        let cur: BTreeSet<String> = uids(&[MIC_BOOK, "AirPods Pro", "Yeti USB"])
            .into_iter()
            .collect();
        let change = diff_input_device_uids(&prev, &cur);
        assert_eq!(
            change,
            DeviceTopologyChange {
                added_uids: vec!["AirPods Pro".to_string()],
                removed_uids: vec![MIC_OBSBOT.to_string()],
            }
        );

        // Identical sets (in any enumeration order) produce an empty diff.
        let same: BTreeSet<String> = uids(&["Yeti USB", MIC_OBSBOT, MIC_BOOK])
            .into_iter()
            .collect();
        assert!(diff_input_device_uids(&same, &prev).is_empty());
    }
}
