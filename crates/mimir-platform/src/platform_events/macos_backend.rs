//! Native macOS backend of [`PlatformEventStream`] (`SPEC-07` `REQ-PLT-01`, `AC-058`).
//!
//! Replaces the `v1.0` 2-second hardware/power polling ticker with pure OS
//! interrupt callbacks, so during idle silence **zero** timers or async tasks
//! wake up (`SPEC-08` §5.2):
//!
//! - **Mic hot-plug**: `AudioObjectAddPropertyListener` on
//!   `kAudioHardwarePropertyDevices` (hardware list changed) and
//!   `kAudioHardwarePropertyDefaultInputDevice` (default input switched). The
//!   callback re-enumerates the input device UIDs and emits the topology delta
//!   via the shared [`diff_input_device_uids`] helper — identical semantics to
//!   the periodic monitor it replaces.
//! - **Sleep/wake**: `IORegisterForSystemPower` root-domain notifications
//!   serviced on a dedicated CoreFoundation run-loop thread; `HasPoweredOn`
//!   maps to [`crate::PowerLifecycleEvent::SystemWoke`] and sleep requests are
//!   acknowledged immediately via `IOAllowPowerChange`.
//!
//! All C symbols are hand-declared with `extern "C"` blocks (zero extra
//! `-sys` crate dependencies) and gated behind `#[cfg(target_os = "macos")]`;
//! the deterministic channel-driven backend covers Linux/CI (see
//! [`crate::PlatformEventStream::channel`]).

use crate::platform_events::PlatformEventHandle;
use crate::system_monitor::{diff_input_device_uids, SystemMonitorEvent};
use std::collections::BTreeSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::thread::JoinHandle;

/// Raw C declarations (CoreAudio, CoreFoundation, IOKit).
///
/// Signatures mirror the macOS SDK headers; four-character-constant property
/// selectors are spelled out in hex with their `'cc cc'` spelling in comments.
mod ffi {
    // C struct members keep their exact SDK field names (`mSelector`, `mData`,
    // ...) so the `#[repr(C)]` layouts stay byte-identical to the headers.
    #![allow(non_snake_case)]

    use std::ffi::c_void;
    use std::os::raw::{c_char, c_int};

    // ===== CoreAudio (AudioHardware.h / AudioObject.h) =====

    pub type OSStatus = c_int;
    pub type AudioObjectID = u32;
    pub type AudioObjectPropertySelector = u32;
    pub type AudioObjectPropertyScope = u32;
    pub type AudioObjectPropertyElement = u32;

    /// `kAudioObjectSystemObject`
    pub const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
    /// `kAudioObjectPropertyElementMaster` (`0`)
    pub const K_AUDIO_OBJECT_ELEMENT_MASTER: AudioObjectPropertyElement = 0;
    /// `kAudioObjectPropertyScopeGlobal` (`'glob'`)
    pub const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: AudioObjectPropertyScope = 0x676C_6F62;
    /// `kAudioHardwarePropertyDevices` (`'dev#'`)
    pub const K_AUDIO_HARDWARE_PROPERTY_DEVICES: AudioObjectPropertySelector = 0x6465_7623;
    /// `kAudioHardwarePropertyDefaultInputDevice` (`'dIn '`)
    pub const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_INPUT_DEVICE: AudioObjectPropertySelector =
        0x6449_6E20;
    /// `kAudioDevicePropertyDeviceUID` (`'uid '`)
    pub const K_AUDIO_DEVICE_PROPERTY_DEVICE_UID: AudioObjectPropertySelector = 0x7569_6420;
    /// `kAudioDevicePropertyStreamConfiguration` (`'slst'`)
    pub const K_AUDIO_DEVICE_PROPERTY_STREAM_CONFIGURATION: AudioObjectPropertySelector =
        0x736C_7374;
    /// `kAudioDevicePropertyScopeInput` (`'inpt'`)
    pub const K_AUDIO_DEVICE_PROPERTY_SCOPE_INPUT: AudioObjectPropertyScope = 0x696E_7074;

    /// `noErr`
    pub const NO_ERR: OSStatus = 0;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct AudioObjectPropertyAddress {
        pub mSelector: AudioObjectPropertySelector,
        pub mScope: AudioObjectPropertyScope,
        pub mElement: AudioObjectPropertyElement,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct AudioBuffer {
        pub mNumberChannels: u32,
        pub mDataByteSize: u32,
        pub mData: *mut c_void,
    }

    /// Variable-length C struct: `mNumberBuffers` entries follow the header, and
    /// the declared `[AudioBuffer; 1]` array extends past its declared length.
    #[repr(C)]
    pub struct AudioBufferList {
        pub mNumberBuffers: u32,
        pub mBuffers: [AudioBuffer; 1],
    }

    pub type AudioObjectPropertyListenerProc = Option<
        unsafe extern "C" fn(
            AudioObjectID,
            u32,
            *const AudioObjectPropertyAddress,
            *mut c_void,
        ) -> OSStatus,
    >;

    #[link(name = "CoreAudio", kind = "framework")]
    extern "C" {
        pub fn AudioObjectAddPropertyListener(
            inObjectID: AudioObjectID,
            inAddress: *const AudioObjectPropertyAddress,
            inListener: AudioObjectPropertyListenerProc,
            inClientData: *mut c_void,
        ) -> OSStatus;
        pub fn AudioObjectRemovePropertyListener(
            inObjectID: AudioObjectID,
            inAddress: *const AudioObjectPropertyAddress,
            inListener: AudioObjectPropertyListenerProc,
            inClientData: *mut c_void,
        ) -> OSStatus;
        pub fn AudioObjectGetPropertyDataSize(
            inObjectID: AudioObjectID,
            inAddress: *const AudioObjectPropertyAddress,
            inQualifierDataSize: u32,
            inQualifierData: *const c_void,
            outDataSize: *mut u32,
        ) -> OSStatus;
        pub fn AudioObjectGetPropertyData(
            inObjectID: AudioObjectID,
            inAddress: *const AudioObjectPropertyAddress,
            inQualifierDataSize: u32,
            inQualifierData: *const c_void,
            ioDataSize: *mut u32,
            outData: *mut c_void,
        ) -> OSStatus;
    }

    // ===== CoreFoundation =====

    pub type CFStringRef = *const c_void;
    /// `kCFStringEncodingUTF8`
    pub const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        pub fn CFStringGetCString(
            theString: CFStringRef,
            buffer: *mut c_char,
            bufferSize: isize,
            encoding: u32,
        ) -> bool;
        pub fn CFRelease(cf: *const c_void);
        pub static kCFRunLoopCommonModes: *const c_void;
        pub fn CFRunLoopGetCurrent() -> *mut c_void;
        pub fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
        pub fn CFRunLoopRemoveSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
        pub fn CFRunLoopRun();
        pub fn CFRunLoopStop(rl: *mut c_void);
    }

    // ===== IOKit power management (IOPMLib.h / IOMessage.h) =====

    pub type IOReturn = c_int;
    /// `mach_port_t` / `io_object_t` / `io_service_t` are `natural_t`-sized.
    pub type MachPort = u32;
    /// `natural_t`
    pub type NaturalT = u32;

    /// `KERN_SUCCESS`
    pub const KERN_SUCCESS: IOReturn = 0;
    /// `MACH_PORT_NULL`
    pub const MACH_PORT_NULL: MachPort = 0;
    /// `kIOMessageSystemWillSleep`
    pub const K_IOMESSAGE_SYSTEM_WILL_SLEEP: NaturalT = 0xE000_0100;
    /// `kIOMessageCanSystemSleep`
    pub const K_IOMESSAGE_CAN_SYSTEM_SLEEP: NaturalT = 0xE000_0103;
    /// `kIOMessageSystemHasPoweredOn`
    pub const K_IOMESSAGE_SYSTEM_HAS_POWERED_ON: NaturalT = 0xE000_0200;

    /// Opaque `IONotificationPort` (zero-sized marker keeps the type FFI-safe
    /// as a behind-pointer C opaque).
    #[repr(C)]
    pub struct IONotificationPort {
        _opaque: [u8; 0],
    }

    pub type IOSystemPowerEventCallback =
        Option<unsafe extern "C" fn(*mut c_void, *mut c_void, NaturalT, *mut c_void)>;

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        /// Deprecated-but-stable variant of `IOMainPort`; resolves the root
        /// power domain port needed for `IOAllowPowerChange` acknowledgements.
        pub fn IOMasterPort(bootstrapPort: MachPort, masterPort: *mut MachPort) -> IOReturn;
        pub fn IORegisterForSystemPower(
            theTarget: *mut c_void,
            theNotifierRef: *mut *mut IONotificationPort,
            callback: IOSystemPowerEventCallback,
            theNotifier: *mut MachPort,
        ) -> MachPort;
        pub fn IONotificationPortGetRunLoopSource(
            notify: *mut IONotificationPort,
        ) -> *mut c_void;
        pub fn IONotificationPortDestroy(notify: *mut IONotificationPort);
        pub fn IOAllowPowerChange(powerPort: MachPort, notification: isize) -> IOReturn;
        pub fn IOObjectRelease(object: MachPort) -> IOReturn;
    }
}

/// Property address of `kAudioHardwarePropertyDevices` (system object, global scope).
fn devices_property_address() -> ffi::AudioObjectPropertyAddress {
    ffi::AudioObjectPropertyAddress {
        mSelector: ffi::K_AUDIO_HARDWARE_PROPERTY_DEVICES,
        mScope: ffi::K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        mElement: ffi::K_AUDIO_OBJECT_ELEMENT_MASTER,
    }
}

/// Property address of `kAudioHardwarePropertyDefaultInputDevice`.
fn default_input_property_address() -> ffi::AudioObjectPropertyAddress {
    ffi::AudioObjectPropertyAddress {
        mSelector: ffi::K_AUDIO_HARDWARE_PROPERTY_DEFAULT_INPUT_DEVICE,
        mScope: ffi::K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        mElement: ffi::K_AUDIO_OBJECT_ELEMENT_MASTER,
    }
}

/// Reads `kAudioHardwarePropertyDevices` into a list of `AudioDeviceID`s.
unsafe fn system_device_ids() -> Vec<ffi::AudioObjectID> {
    let address = devices_property_address();
    let mut data_size: u32 = 0;
    if ffi::AudioObjectGetPropertyDataSize(
        ffi::K_AUDIO_OBJECT_SYSTEM_OBJECT,
        &address,
        0,
        std::ptr::null(),
        &mut data_size,
    ) != ffi::NO_ERR
        || data_size == 0
    {
        return Vec::new();
    }
    let count = (data_size as usize) / std::mem::size_of::<ffi::AudioObjectID>();
    let mut device_ids: Vec<ffi::AudioObjectID> = vec![0; count];
    let mut io_size = data_size;
    if ffi::AudioObjectGetPropertyData(
        ffi::K_AUDIO_OBJECT_SYSTEM_OBJECT,
        &address,
        0,
        std::ptr::null(),
        &mut io_size,
        device_ids.as_mut_ptr() as *mut c_void,
    ) != ffi::NO_ERR
    {
        return Vec::new();
    }
    device_ids
}

/// `true` when the device exposes at least one input channel
/// (`kAudioDevicePropertyStreamConfiguration` in the input scope).
unsafe fn device_has_input_channels(device_id: ffi::AudioObjectID) -> bool {
    let address = ffi::AudioObjectPropertyAddress {
        mSelector: ffi::K_AUDIO_DEVICE_PROPERTY_STREAM_CONFIGURATION,
        mScope: ffi::K_AUDIO_DEVICE_PROPERTY_SCOPE_INPUT,
        mElement: ffi::K_AUDIO_OBJECT_ELEMENT_MASTER,
    };
    let mut data_size: u32 = 0;
    if ffi::AudioObjectGetPropertyDataSize(device_id, &address, 0, std::ptr::null(), &mut data_size)
        != ffi::NO_ERR
        || data_size == 0
    {
        return false;
    }
    // `AudioBufferList` is variable-length and contains raw pointers: allocate
    // `u64`-aligned storage so every member stays naturally aligned.
    let words =
        (data_size as usize + std::mem::size_of::<u64>() - 1) / std::mem::size_of::<u64>();
    let mut storage: Vec<u64> = vec![0; words];
    let mut io_size = data_size;
    if ffi::AudioObjectGetPropertyData(
        device_id,
        &address,
        0,
        std::ptr::null(),
        &mut io_size,
        storage.as_mut_ptr() as *mut c_void,
    ) != ffi::NO_ERR
    {
        return false;
    }
    let list = &*(storage.as_ptr() as *const ffi::AudioBufferList);
    let buffer_count = list.mNumberBuffers as usize;
    if buffer_count == 0 {
        return false;
    }
    // The variable-length `mBuffers` array extends past its declared `[..; 1]`.
    let buffers = std::ptr::slice_from_raw_parts(list.mBuffers.as_ptr(), buffer_count);
    let buffers = &*buffers;
    buffers.iter().any(|buffer| buffer.mNumberChannels > 0)
}

/// Reads `kAudioDevicePropertyDeviceUID` as an owned `String`.
unsafe fn device_uid(device_id: ffi::AudioObjectID) -> Option<String> {
    let address = ffi::AudioObjectPropertyAddress {
        mSelector: ffi::K_AUDIO_DEVICE_PROPERTY_DEVICE_UID,
        mScope: ffi::K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        mElement: ffi::K_AUDIO_OBJECT_ELEMENT_MASTER,
    };
    let mut uid: ffi::CFStringRef = std::ptr::null();
    let mut data_size = std::mem::size_of::<ffi::CFStringRef>() as u32;
    if ffi::AudioObjectGetPropertyData(
        device_id,
        &address,
        0,
        std::ptr::null(),
        &mut data_size,
        &mut uid as *mut ffi::CFStringRef as *mut c_void,
    ) != ffi::NO_ERR
    {
        return None;
    }
    if uid.is_null() {
        return None;
    }
    let mut buffer: [std::os::raw::c_char; 1024] = [0; 1024];
    let copied = ffi::CFStringGetCString(
        uid,
        buffer.as_mut_ptr(),
        buffer.len() as isize,
        ffi::K_CF_STRING_ENCODING_UTF8,
    );
    ffi::CFRelease(uid);
    if !copied {
        return None;
    }
    let cstr = std::ffi::CStr::from_ptr(buffer.as_ptr());
    Some(cstr.to_string_lossy().into_owned())
}

/// Enumerates the current hardware *input* device UIDs (devices exposing at
/// least one input channel), mirroring the UID list the periodic
/// `SystemPowerAndDeviceMonitor` tick used to diff.
unsafe fn enumerate_input_device_uids() -> Vec<String> {
    let mut uids = Vec::new();
    for device_id in system_device_ids() {
        if device_has_input_channels(device_id) {
            if let Some(uid) = device_uid(device_id) {
                uids.push(uid);
            }
        }
    }
    uids
}

/// Callback-shared CoreAudio listener state: the event delivery handle plus the
/// last observed input topology.
struct DeviceWatchState {
    handle: PlatformEventHandle,
    last_uids: Mutex<BTreeSet<String>>,
}

impl DeviceWatchState {
    fn new(handle: PlatformEventHandle) -> Self {
        Self {
            handle,
            last_uids: Mutex::new(BTreeSet::new()),
        }
    }

    fn current_topology(&self) -> BTreeSet<String> {
        let uids = unsafe { enumerate_input_device_uids() };
        uids.into_iter().collect()
    }

    /// `kAudioHardwarePropertyDevices` fired: re-enumerate and emit the
    /// (non-empty) topology delta.
    fn on_device_list_changed(&self) {
        let current = self.current_topology();
        let mut last = self.last_uids.lock().expect("device topology lock");
        let change = diff_input_device_uids(&last, &current);
        *last = current;
        if !change.is_empty() {
            self.handle
                .try_send(SystemMonitorEvent::DeviceTopology(change));
        }
    }

    /// `kAudioHardwarePropertyDefaultInputDevice` fired: emit the topology delta
    /// when hardware actually changed; otherwise emit an empty
    /// `DeviceTopologyChange` as a pure "re-run the mic selector" nudge.
    fn on_default_input_changed(&self) {
        let current = self.current_topology();
        let mut last = self.last_uids.lock().expect("device topology lock");
        let change = diff_input_device_uids(&last, &current);
        let topology_changed = !change.is_empty();
        *last = current;
        if topology_changed {
            self.handle
                .try_send(SystemMonitorEvent::DeviceTopology(change));
        } else {
            self.handle.notify_input_reconcile();
        }
    }
}

/// CoreAudio invokes this on its own dispatch thread for every registered
/// hardware property change; it never blocks (non-blocking `try_send` only).
unsafe extern "C" fn hardware_property_listener(
    _object_id: ffi::AudioObjectID,
    number_addresses: u32,
    addresses: *const ffi::AudioObjectPropertyAddress,
    client_data: *mut c_void,
) -> ffi::OSStatus {
    let state = &*(client_data as *const DeviceWatchState);
    for index in 0..number_addresses {
        let address = *addresses.add(index as usize);
        if address.mSelector == ffi::K_AUDIO_HARDWARE_PROPERTY_DEVICES {
            state.on_device_list_changed();
        } else if address.mSelector == ffi::K_AUDIO_HARDWARE_PROPERTY_DEFAULT_INPUT_DEVICE {
            state.on_default_input_changed();
        }
    }
    ffi::NO_ERR
}

/// Registered CoreAudio hardware property listeners
/// (`kAudioHardwarePropertyDevices` + `kAudioHardwarePropertyDefaultInputDevice`)
/// replacing the `v1.0` 2-second device enumeration poll.
pub struct CoreAudioDeviceWatcher {
    /// Kept alive for exactly as long as the listeners are registered. The
    /// `Drop` impl intentionally leaks one `Arc` reference: CoreAudio may be
    /// mid-callback on its own thread while listener removal takes effect, so
    /// the callback state must outlive the watcher (a few hundred bytes per
    /// process, by design).
    state: Arc<DeviceWatchState>,
}

impl CoreAudioDeviceWatcher {
    fn install(handle: PlatformEventHandle) -> anyhow::Result<Self> {
        let state = Arc::new(DeviceWatchState::new(handle));
        // Baseline the current topology so the first hardware change produces a
        // minimal diff (mirrors the monitor's first-tick semantics).
        *state.last_uids.lock().expect("device topology lock") = state.current_topology();

        let devices_address = devices_property_address();
        let default_input_address = default_input_property_address();
        let client_data = Arc::as_ptr(&state) as *mut c_void;

        unsafe {
            let status = ffi::AudioObjectAddPropertyListener(
                ffi::K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &devices_address,
                Some(hardware_property_listener),
                client_data,
            );
            if status != ffi::NO_ERR {
                anyhow::bail!(
                    "AudioObjectAddPropertyListener(kAudioHardwarePropertyDevices) \
                     failed with OSStatus {status}"
                );
            }
            let status = ffi::AudioObjectAddPropertyListener(
                ffi::K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &default_input_address,
                Some(hardware_property_listener),
                client_data,
            );
            if status != ffi::NO_ERR {
                // Un-register the first listener before failing so no *new*
                // callbacks can start. One `Arc` reference is still leaked
                // below: a callback dispatched before the removal completed may
                // be reading `state` on a CoreAudio thread right now.
                let _ = ffi::AudioObjectRemovePropertyListener(
                    ffi::K_AUDIO_OBJECT_SYSTEM_OBJECT,
                    &devices_address,
                    Some(hardware_property_listener),
                    client_data,
                );
                std::mem::forget(state.clone());
                anyhow::bail!(
                    "AudioObjectAddPropertyListener(kAudioHardwarePropertyDefaultInputDevice) \
                     failed with OSStatus {status}"
                );
            }
        }
        Ok(Self { state })
    }
}

impl Drop for CoreAudioDeviceWatcher {
    fn drop(&mut self) {
        let devices_address = devices_property_address();
        let default_input_address = default_input_property_address();
        let client_data = Arc::as_ptr(&self.state) as *mut c_void;
        unsafe {
            let _ = ffi::AudioObjectRemovePropertyListener(
                ffi::K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &devices_address,
                Some(hardware_property_listener),
                client_data,
            );
            let _ = ffi::AudioObjectRemovePropertyListener(
                ffi::K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &default_input_address,
                Some(hardware_property_listener),
                client_data,
            );
        }
        // Intentionally leak one reference: a callback may still be executing on
        // a CoreAudio thread while the removals above take effect.
        std::mem::forget(self.state.clone());
    }
}

/// State shared between the IOKit power run-loop thread, its callback, and the
/// owning watcher. The `CFRunLoopRef` is stored as a `usize` so the struct
/// stays `Send + Sync` without raw pointer fields.
struct PowerWatchShared {
    handle: PlatformEventHandle,
    stop_requested: AtomicBool,
    runloop: Mutex<Option<usize>>,
    master_port: AtomicU32,
}

/// IOKit `IORegisterForSystemPower` sleep/wake notifications serviced on a
/// dedicated CoreFoundation run-loop thread, replacing the `v1.0` wall-vs-
/// monotonic clock polling.
pub struct IOKitPowerWatcher {
    shared: Arc<PowerWatchShared>,
    thread: Option<JoinHandle<()>>,
}

impl IOKitPowerWatcher {
    fn install(handle: PlatformEventHandle) -> anyhow::Result<Self> {
        let shared = Arc::new(PowerWatchShared {
            handle,
            stop_requested: AtomicBool::new(false),
            runloop: Mutex::new(None),
            master_port: AtomicU32::new(0),
        });
        let thread_shared = shared.clone();
        let (ready_tx, ready_rx) = std_mpsc::channel::<anyhow::Result<()>>();
        let thread = std::thread::Builder::new()
            .name("mimir-iokit-power".to_string())
            .spawn(move || run_power_runloop(thread_shared, ready_tx))
            .map_err(|err| anyhow::anyhow!("spawning IOKit power run-loop thread: {err}"))?;
        // Surface registration failures from the run-loop thread before
        // returning, so `PlatformEventStream::with_capacity` can fall back to
        // the channel-driven backend.
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                shared,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => Err(anyhow::anyhow!(
                "IOKit power run-loop thread exited before registration completed"
            )),
        }
    }
}

impl Drop for IOKitPowerWatcher {
    fn drop(&mut self) {
        self.shared.stop_requested.store(true, Ordering::SeqCst);
        if let Some(runloop) = *self.shared.runloop.lock().expect("power runloop lock") {
            unsafe { ffi::CFRunLoopStop(runloop as *mut c_void) };
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Runs on the dedicated power thread: registers the root-domain interest, adds
/// its run-loop source to this thread's run loop, reports readiness, then parks
/// inside `CFRunLoopRun()` — woken *only* by power notifications or
/// `CFRunLoopStop` (zero periodic wakeups).
fn run_power_runloop(shared: Arc<PowerWatchShared>, ready: std_mpsc::Sender<anyhow::Result<()>>) {
    unsafe {
        // Root power domain port, needed to acknowledge sleep transitions.
        let mut master_port: ffi::MachPort = 0;
        if ffi::IOMasterPort(ffi::MACH_PORT_NULL, &mut master_port) != ffi::KERN_SUCCESS {
            let _ = ready.send(Err(anyhow::anyhow!("IOMasterPort failed")));
            return;
        }
        shared.master_port.store(master_port, Ordering::Release);

        let mut notify_port: *mut ffi::IONotificationPort = std::ptr::null_mut();
        let mut notifier: ffi::MachPort = 0;
        // The context is intentionally leaked for the process lifetime: IOKit
        // may dispatch a callback concurrently with teardown (same rule as the
        // CoreAudio listener state).
        let context = Arc::into_raw(shared.clone()) as *mut c_void;
        let notifier_object = ffi::IORegisterForSystemPower(
            context,
            &mut notify_port,
            Some(system_power_callback),
            &mut notifier,
        );
        if notifier_object == 0 || notify_port.is_null() {
            drop(Arc::from_raw(context as *mut PowerWatchShared));
            let _ = ready.send(Err(anyhow::anyhow!(
                "IORegisterForSystemPower failed"
            )));
            return;
        }
        let runloop_source = ffi::IONotificationPortGetRunLoopSource(notify_port);
        if runloop_source.is_null() {
            ffi::IONotificationPortDestroy(notify_port);
            drop(Arc::from_raw(context as *mut PowerWatchShared));
            let _ = ready.send(Err(anyhow::anyhow!(
                "IONotificationPortGetRunLoopSource returned null"
            )));
            return;
        }
        let runloop = ffi::CFRunLoopGetCurrent();
        ffi::CFRunLoopAddSource(runloop, runloop_source, ffi::kCFRunLoopCommonModes);

        *shared.runloop.lock().expect("power runloop lock") = Some(runloop as usize);
        let _ = ready.send(Ok(()));

        if !shared.stop_requested.load(Ordering::Acquire) {
            ffi::CFRunLoopRun();
        }

        // Teardown happens on the run loop's own thread after `CFRunLoopRun`
        // returned (stopped by `Drop`): remove the source, destroy the
        // notification port, and release the notifier object. `context` stays
        // leaked on purpose (see registration above).
        ffi::CFRunLoopRemoveSource(runloop, runloop_source, ffi::kCFRunLoopCommonModes);
        ffi::IONotificationPortDestroy(notify_port);
        let _ = ffi::IOObjectRelease(notifier_object);
    }
}

/// IOKit root-domain power callback, serviced on the dedicated run-loop thread.
unsafe extern "C" fn system_power_callback(
    context: *mut c_void,
    _notifier: *mut c_void,
    message_type: ffi::NaturalT,
    message_argument: *mut c_void,
) {
    let shared = &*(context as *const PowerWatchShared);
    match message_type {
        ffi::K_IOMESSAGE_SYSTEM_HAS_POWERED_ON => {
            // The system slept and woke: force the audio worker to rebuild the
            // capture stream even when the device topology is unchanged
            // (`crate::PowerLifecycleEvent::SystemWoke`, `REQ-UI-07`).
            let _ = shared.handle.notify_system_woke();
        }
        ffi::K_IOMESSAGE_SYSTEM_WILL_SLEEP | ffi::K_IOMESSAGE_CAN_SYSTEM_SLEEP => {
            // Acknowledge immediately so macOS never waits out its 30 s grace
            // period on Mimir's behalf.
            let power_port = shared.master_port.load(Ordering::Acquire);
            let _ = ffi::IOAllowPowerChange(power_port, message_argument as isize);
        }
        _ => {}
    }
}

/// Registered native OS listeners backing a [`PlatformEventStream`] on macOS.
pub struct NativePlatformBackend {
    _coreaudio: CoreAudioDeviceWatcher,
    _power: IOKitPowerWatcher,
}

impl NativePlatformBackend {
    /// Registers the CoreAudio hardware property listeners and the IOKit
    /// sleep/wake notifications. Fails (so the stream can fall back to the
    /// channel-driven backend) only when OS registration itself fails.
    pub fn install(handle: PlatformEventHandle) -> anyhow::Result<Self> {
        let coreaudio = CoreAudioDeviceWatcher::install(handle.clone())?;
        let power = IOKitPowerWatcher::install(handle)?;
        Ok(Self {
            _coreaudio: coreaudio,
            _power: power,
        })
    }
}
