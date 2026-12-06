use std::{
    cell::{Cell, UnsafeCell},
    ffi::c_void,
    ptr::{self, NonNull},
    rc::Rc,
    slice,
    time::{Duration, Instant},
};

use objc2::MainThreadMarker;
use objc2_app_kit::NSApplication;
use objc2_core_foundation::{CFIndex, CFRetained, CFRunLoop, CFRunLoopMode, kCFRunLoopCommonModes};
use objc2_io_kit::{
    IOHIDAccessType, IOHIDCheckAccess, IOHIDDevice, IOHIDElement, IOHIDElementType,
    IOHIDReportType, IOHIDRequestType, IOHIDValue, IORegistryEntryGetRegistryEntryID, IOReturn,
    kIOHIDOptionsTypeNone, kIOReturnNotPermitted, kIOReturnNotPrivileged, kIOReturnSuccess,
};

use crate::diagnostics::event;
use crate::input::{BluetoothDeviceError, Devices, elite_bluetooth_device};

const KEYBOARD_REPORT: u32 = 5;
const GAMEPAD_REPORT: u32 = 1;
const REPORT_BUFFER_SIZE: usize = 64;
const FIRST_FUNCTION_USAGE: u8 = 0x3a;
const LAST_FUNCTION_USAGE: u8 = 0x45;
const ALL_KEYS: u16 = (1 << 12) - 1;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Keys {
    pub(crate) last: Option<u8>,
    counts: [u32; 12],
}

impl Keys {
    pub(crate) fn count(&self, key: u8) -> u32 {
        self.counts[usize::from(key - 1)]
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Status {
    #[default]
    Disconnected,
    Paused,
    PermissionNeeded,
    PermissionPending,
    PermissionDenied,
    PermissionGrantedButBlocked,
    Listening,
    Synchronizing,
    MultipleDevices,
    Unavailable,
    OpenFailed(IOReturn),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct View {
    pub(crate) status: Status,
    pub(crate) keys: Keys,
    pub(crate) profile_slot: Option<u8>,
    pub(crate) paddles: u8,
}

#[derive(Default)]
pub(crate) struct BluetoothHid {
    window_active: bool,
    session: Option<Session>,
    last_device: Option<u64>,
    permission: Permission,
    paused_at: Option<u64>,
    retry_at: Option<Instant>,
    status: Status,
    keys: Rc<Cell<Keys>>,
}

#[derive(Default)]
struct Permission {
    requested: bool,
    refused: Option<IOHIDAccessType>,
}

impl Permission {
    fn before_open(&self, access: IOHIDAccessType) -> Option<Status> {
        // IOHIDDeviceOpen can initiate the system prompt itself. Wait for the
        // user's click while the decision is unknown. For a decided permission
        // the actual open of this one gamepad determines device availability.
        if access == IOHIDAccessType::Unknown && !self.requested {
            Some(Status::PermissionNeeded)
        } else if self.refused == Some(access) {
            Some(Self::refusal_status(access))
        } else {
            None
        }
    }

    fn refusal_status(access: IOHIDAccessType) -> Status {
        match access {
            IOHIDAccessType::Granted => Status::PermissionGrantedButBlocked,
            IOHIDAccessType::Denied => Status::PermissionDenied,
            _ => Status::PermissionPending,
        }
    }
}

impl BluetoothHid {
    pub(crate) fn set_window_active(&mut self, active: bool) {
        self.window_active = active;
        if !active {
            self.pause();
        }
    }

    pub(crate) fn request_access(&mut self) {
        // The next foreground poll opens the selected Elite and lets IOKit
        // request access where needed. Opening System Settings is a separate action.
        self.permission.requested = true;
        self.retry_at = None;
    }

    pub(crate) fn reset_counts(&self) {
        self.keys.set(Keys::default());
    }

    pub(crate) fn poll(&mut self, devices: Devices) -> View {
        let status = self.refresh(devices);
        if self.status != status {
            let label = match status {
                Status::Disconnected => "disconnected",
                Status::Paused => "paused",
                Status::PermissionNeeded => "permission_needed",
                Status::PermissionPending => "permission_pending",
                Status::PermissionDenied => "permission_denied",
                Status::PermissionGrantedButBlocked => "permission_granted_but_blocked",
                Status::Listening => "listening",
                Status::Synchronizing => "synchronizing",
                Status::MultipleDevices => "multiple_devices",
                Status::Unavailable => "unavailable",
                Status::OpenFailed(_) => "open_failed",
            };
            event("tester.hid", label, Duration::ZERO, 0);
            self.status = status;
        }
        View {
            status: self.status,
            keys: self.keys.get(),
            profile_slot: self
                .session
                .as_ref()
                .and_then(|session| session.context.profile_slot.get()),
            paddles: self
                .session
                .as_ref()
                .map_or(0, |session| session.context.paddles(Instant::now())),
        }
    }

    fn refresh(&mut self, devices: Devices) -> Status {
        let expected = match devices {
            Devices::One(id) => id,
            other => {
                self.pause();
                return match other {
                    Devices::None => Status::Disconnected,
                    Devices::Multiple => Status::MultipleDevices,
                    _ => Status::Unavailable,
                };
            }
        };
        let same_device = self.last_device == Some(expected);
        if !same_device {
            self.last_device = Some(expected);
            self.keys.set(Keys::default());
            self.permission.refused = None;
            self.retry_at = None;
        }
        if !self.window_active || !app_has_key_window() {
            self.pause();
            return match (same_device, self.status) {
                (true, Status::PermissionNeeded) if self.permission.requested => {
                    Status::PermissionPending
                }
                (
                    true,
                    status @ (Status::PermissionNeeded
                    | Status::PermissionPending
                    | Status::PermissionDenied
                    | Status::PermissionGrantedButBlocked),
                ) => status,
                _ => Status::Paused,
            };
        }
        if let Some(session) = &self.session {
            if session.device_id == expected && !session.context.removed.get() {
                return session.status();
            }
            self.pause();
        }
        let now = Instant::now();
        if self.retry_at.is_some_and(|retry| now < retry) {
            return self.status;
        }
        self.retry_at = Some(now + Duration::from_secs(1));
        let access = IOHIDCheckAccess(IOHIDRequestType::ListenEvent);
        if let Some(status) = self.permission.before_open(access) {
            return status;
        }
        match Session::open(self.keys.clone(), expected, self.paused_at.unwrap_or(0)) {
            Ok(session) => {
                let status = session.status();
                self.session = Some(session);
                status
            }
            Err(Status::OpenFailed(code))
                if [kIOReturnNotPrivileged, kIOReturnNotPermitted].contains(&(code as u32)) =>
            {
                self.permission.refused = Some(access);
                Permission::refusal_status(access)
            }
            Err(status) => status,
        }
    }

    fn pause(&mut self) {
        self.retry_at = None;
        self.permission.refused = None;
        if self.session.take().is_some() {
            // IOHIDValue timestamps use mach_absolute_time units on macOS.
            self.paused_at = Some(unsafe { mach_absolute_time() });
        }
    }
}

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
}

struct Session {
    device: CFRetained<IOHIDDevice>,
    device_id: u64,
    run_loop: CFRetained<CFRunLoop>,
    mode: &'static CFRunLoopMode,
    context: Box<ReportContext>,
}

struct ReportContext {
    // IOKit writes to this stable allocation while the callbacks are registered.
    buffer: UnsafeCell<[u8; REPORT_BUFFER_SIZE]>,
    enabled: Cell<bool>,
    removed: Cell<bool>,
    held: Cell<u16>,
    synchronizing: Cell<bool>,
    timestamp: Cell<u64>,
    keys: Rc<Cell<Keys>>,
    profile_slot: Cell<Option<u8>>,
    profile_timestamp: Cell<u64>,
    held_paddles: Cell<u8>,
    paddle_flash: Cell<[Option<Instant>; 4]>,
}

impl ReportContext {
    fn new(keys: Rc<Cell<Keys>>, held: u16, timestamp: u64) -> Self {
        Self {
            buffer: UnsafeCell::new([0; REPORT_BUFFER_SIZE]),
            enabled: Cell::new(true),
            removed: Cell::new(false),
            held: Cell::new(held),
            synchronizing: Cell::new(false),
            timestamp: Cell::new(timestamp),
            keys,
            profile_slot: Cell::new(None),
            profile_timestamp: Cell::new(timestamp),
            held_paddles: Cell::new(0),
            paddle_flash: Cell::new([None; 4]),
        }
    }

    fn buffer_ptr(&self) -> NonNull<u8> {
        NonNull::new(self.buffer.get().cast::<u8>()).expect("owned report buffer")
    }

    fn observe(&self, report: &[u8], timestamp: u64) {
        let Some(held) = function_keys(report) else {
            return;
        };
        let previous = self.timestamp.get();
        if timestamp != 0 && timestamp < previous {
            return;
        }
        self.timestamp.set(previous.max(timestamp));
        self.synchronizing.set(false);
        let new = held & !self.held.replace(held);
        if new == 0 {
            return;
        }
        let mut keys = self.keys.get();
        for (index, count) in keys.counts.iter_mut().enumerate() {
            if new & (1 << index) != 0 {
                *count = count.saturating_add(1);
                keys.last = Some(index as u8 + 1);
            }
        }
        self.keys.set(keys);
    }

    fn observe_profile(&self, report: &[u8], timestamp: u64) {
        let Some((slot, paddles)) = gamepad_profile_report(report) else {
            return;
        };
        let previous = self.profile_timestamp.get();
        if timestamp != 0 && timestamp < previous {
            return;
        }
        self.profile_timestamp.set(previous.max(timestamp));
        if self.profile_slot.replace(Some(slot)) != Some(slot) {
            event(
                "input.bluetooth_profile",
                "slot",
                Duration::ZERO,
                usize::from(slot),
            );
        }
        let pressed = paddles & !self.held_paddles.replace(paddles);
        if pressed != 0 {
            let mut flashes = self.paddle_flash.get();
            let end = Instant::now() + Duration::from_millis(350);
            for (index, flash) in flashes.iter_mut().enumerate() {
                if pressed & (1 << index) != 0 {
                    *flash = Some(end);
                }
            }
            self.paddle_flash.set(flashes);
            event(
                "input.bluetooth_paddles",
                "press_mask",
                Duration::ZERO,
                usize::from(pressed),
            );
        }
    }

    fn paddles(&self, now: Instant) -> u8 {
        self.paddle_flash
            .get()
            .into_iter()
            .enumerate()
            .fold(self.held_paddles.get(), |mask, (index, flash)| {
                mask | (u8::from(flash.is_some_and(|end| end > now)) << index)
            })
    }
}

impl Session {
    fn status(&self) -> Status {
        if self.context.synchronizing.get() {
            Status::Synchronizing
        } else {
            Status::Listening
        }
    }

    fn open(keys: Rc<Cell<Keys>>, expected: u64, paused_at: u64) -> Result<Self, Status> {
        let device = elite_bluetooth_device().map_err(|error| match error {
            BluetoothDeviceError::Unavailable => Status::Unavailable,
            BluetoothDeviceError::MultipleDevices => Status::MultipleDevices,
        })?;
        let mut device_id = 0;
        // The live registry ID distinguishes a focus change from a new connection.
        let registry_status =
            unsafe { IORegistryEntryGetRegistryEntryID(device.service(), &mut device_id) };
        if registry_status != kIOReturnSuccess || device_id != expected {
            return Err(Status::Unavailable);
        }
        let run_loop = CFRunLoop::main().ok_or(Status::Unavailable)?;
        // Core Foundation supplies this process-wide run loop mode.
        let mode = unsafe { kCFRunLoopCommonModes }.ok_or(Status::Unavailable)?;
        let opened_at = unsafe { mach_absolute_time() };
        let result = device.open(kIOHIDOptionsTypeNone);
        if result != kIOReturnSuccess {
            return Err(Status::OpenFailed(result));
        }
        let baseline = initial_keys(&device, paused_at);
        let context = Box::new(ReportContext::new(keys, baseline.held, opened_at));
        context.synchronizing.set(baseline.known != ALL_KEYS);
        let state = ptr::from_ref(context.as_ref()).cast_mut().cast();
        // UI polling, callbacks and teardown run on the main loop. The box
        // and report buffer live until the device has been unscheduled and closed.
        unsafe {
            device.register_input_report_with_time_stamp_callback(
                context.buffer_ptr(),
                REPORT_BUFFER_SIZE as CFIndex,
                Some(input_report),
                state,
            );
            device.register_removal_callback(Some(device_removed), state);
            device.schedule_with_run_loop(&run_loop, mode);
        }
        Ok(Self {
            device,
            device_id,
            run_loop,
            mode,
            context,
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.context.enabled.set(false);
        // Unhook on the same main loop before releasing the buffer and callback state.
        unsafe {
            self.device
                .unschedule_from_run_loop(&self.run_loop, self.mode);
            self.device.register_input_report_with_time_stamp_callback(
                self.context.buffer_ptr(),
                REPORT_BUFFER_SIZE as CFIndex,
                None,
                ptr::null_mut(),
            );
            self.device.register_removal_callback(None, ptr::null_mut());
        }
        self.device.close(kIOHIDOptionsTypeNone);
    }
}

unsafe extern "C-unwind" fn input_report(
    context: *mut c_void,
    result: IOReturn,
    _: *mut c_void,
    kind: IOHIDReportType,
    report_id: u32,
    bytes: NonNull<u8>,
    length: CFIndex,
    timestamp: u64,
) {
    if context.is_null()
        || result != kIOReturnSuccess
        || kind != IOHIDReportType::Input
        || !app_has_key_window()
    {
        return;
    }
    // IOKit calls with the registered box and valid report bytes for this call.
    let state = unsafe { &*context.cast::<ReportContext>() };
    if state.enabled.get() && !state.removed.get() {
        match (report_id, length) {
            (KEYBOARD_REPORT, 8 | 9) => {
                let report = unsafe { slice::from_raw_parts(bytes.as_ptr(), length as usize) };
                state.observe(report, timestamp);
            }
            (GAMEPAD_REPORT, 19 | 20) => {
                let report = unsafe { slice::from_raw_parts(bytes.as_ptr(), length as usize) };
                state.observe_profile(report, timestamp);
            }
            _ => {}
        }
    }
}

unsafe extern "C-unwind" fn device_removed(context: *mut c_void, _: IOReturn, _: *mut c_void) {
    if !context.is_null() {
        // The box remains live until the device is unscheduled on this loop.
        unsafe { &*context.cast::<ReportContext>() }
            .removed
            .set(true);
    }
}

struct Baseline {
    held: u16,
    known: u16,
}

impl Baseline {
    // Until a key is confirmed released, its appearance in the first report can predate focus.
    fn from_values(paused_at: u64, values: impl Iterator<Item = (u16, u64, CFIndex)>) -> Self {
        let mut baseline = Self {
            held: ALL_KEYS,
            known: 0,
        };
        for (key, timestamp, value) in values {
            if timestamp > paused_at {
                baseline.known |= key;
                if value == 0 {
                    baseline.held &= !key;
                }
            }
        }
        baseline
    }
}

fn initial_keys(device: &IOHIDDevice, paused_at: u64) -> Baseline {
    let Some(elements) = (unsafe { device.matching_elements(None, kIOHIDOptionsTypeNone) }) else {
        return Baseline {
            held: ALL_KEYS,
            known: 0,
        };
    };
    // IOKit documents that matched elements are all IOHIDElement objects.
    let elements = unsafe { elements.cast_unchecked::<IOHIDElement>() };
    Baseline::from_values(
        paused_at,
        elements.iter().filter_map(|element| {
            let usage = element.usage();
            if element.report_id() != KEYBOARD_REPORT
                || element.usage_page() != 7
                || !matches!(
                    element.r#type(),
                    IOHIDElementType::Input_Misc
                        | IOHIDElementType::Input_Button
                        | IOHIDElementType::Input_ScanCodes
                )
                || !(u32::from(FIRST_FUNCTION_USAGE)..=u32::from(LAST_FUNCTION_USAGE))
                    .contains(&usage)
            {
                return None;
            }
            let key = 1 << (usage - u32::from(FIRST_FUNCTION_USAGE));
            let mut value: Option<NonNull<IOHIDValue>> = None;
            // The element is a keyboard input from this open device. The borrowed
            // value is consumed before the next IOKit call can replace it.
            let status = unsafe { device.value(&element, NonNull::from(&mut value).cast()) };
            if status != kIOReturnSuccess {
                return None;
            }
            let value = unsafe { value?.as_ref() };
            Some((key, value.time_stamp(), value.integer_value()))
        }),
    )
}

fn app_has_key_window() -> bool {
    let Some(main) = MainThreadMarker::new() else {
        return false;
    };
    let app = NSApplication::sharedApplication(main);
    app.isActive() && app.keyWindow().is_some()
}

fn gamepad_profile_report(report: &[u8]) -> Option<(u8, u8)> {
    // The Elite 2 BLE gamepad report has 19 payload bytes. IOKit can prefix
    // the report ID. The low two bits of payload byte 16 hold the slot.
    let payload = match report {
        [1, payload @ ..] if payload.len() == 19 => payload,
        payload if payload.len() == 19 => payload,
        _ => return None,
    };
    Some((payload[16] & 0x03, payload[18] & 0x0f))
}

fn function_keys(report: &[u8]) -> Option<u16> {
    // The six key usages follow the modifier and reserved bytes. Some IOKit
    // paths include the report ID at the head of the callback buffer.
    let keys = match report {
        [5, _, _, keys @ ..] if keys.len() == 6 => keys,
        [_, _, keys @ ..] if keys.len() == 6 => keys,
        _ => return None,
    };
    if keys.iter().any(|usage| matches!(usage, 1..=3)) {
        return None;
    }
    let mut held = 0;
    for &usage in keys {
        if (FIRST_FUNCTION_USAGE..=LAST_FUNCTION_USAGE).contains(&usage) {
            held |= 1 << (usage - FIRST_FUNCTION_USAGE);
        }
    }
    Some(held)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(usage: u8) -> [u8; 9] {
        [5, 0, 0, usage, 0, 0, 0, 0, 0]
    }

    #[test]
    fn unknown_access_waits_for_one_click_then_allows_the_device_open() {
        let mut permission = Permission::default();
        let unknown = IOHIDAccessType::Unknown;
        assert_eq!(
            permission.before_open(unknown),
            Some(Status::PermissionNeeded)
        );
        permission.requested = true;
        assert_eq!(permission.before_open(unknown), None);
        permission.refused = Some(unknown);
        assert_eq!(
            permission.before_open(unknown),
            Some(Status::PermissionPending)
        );
        assert_eq!(permission.before_open(IOHIDAccessType::Granted), None);
    }

    #[test]
    fn decided_permission_uses_device_open_and_retains_the_reason_for_refusal() {
        for (access, status) in [
            (IOHIDAccessType::Denied, Status::PermissionDenied),
            (
                IOHIDAccessType::Granted,
                Status::PermissionGrantedButBlocked,
            ),
        ] {
            let mut hid = BluetoothHid::default();
            assert_eq!(hid.permission.before_open(access), None);
            hid.permission.refused = Some(access);
            assert_eq!(hid.permission.before_open(access), Some(status));
            hid.pause();
            assert_eq!(hid.permission.before_open(access), None);
        }
    }

    #[test]
    fn reads_function_usages_with_or_without_id() {
        for (key, usage) in [(8, 0x41), (9, 0x42), (10, 0x43), (12, 0x45)] {
            let bytes = report(usage);
            assert_eq!(function_keys(&bytes), Some(1 << (key - 1)));
            assert_eq!(function_keys(&bytes[1..]), Some(1 << (key - 1)));
        }
        assert_eq!(function_keys(&report(0x04)), Some(0));
        assert_eq!(function_keys(&report(1)), None);
        assert_eq!(function_keys(&[1, 0, 0, 0x42, 0, 0, 0, 0, 0]), None);
        assert_eq!(function_keys(&[5, 0, 0, 0x42]), None);
    }

    #[test]
    fn tracks_ble_profile_reports_separately_from_keyboard_reports() {
        let state = ReportContext::new(Rc::default(), 0, 10);
        let mut bytes = [0; 20];
        bytes[0] = 1;
        for slot in 0..=3 {
            bytes[17] = 0x80 | slot;
            assert_eq!(gamepad_profile_report(&bytes), Some((slot, 0)));
            assert_eq!(gamepad_profile_report(&bytes[1..]), Some((slot, 0)));
            state.observe_profile(&bytes, 11 + u64::from(slot));
            assert_eq!(state.profile_slot.get(), Some(slot));
        }
        bytes[17] = 0;
        state.observe_profile(&bytes, 12);
        assert_eq!(state.profile_slot.get(), Some(3));
        state.observe_profile(&bytes[..17], 20);
        assert_eq!(state.profile_slot.get(), Some(3));
        state.observe(&report(0x42), 13);
        assert_eq!(state.keys.get().count(9), 1);
        assert_eq!(state.profile_slot.get(), Some(3));
        state.observe_profile(&bytes[1..], 21);
        assert_eq!(state.profile_slot.get(), Some(0));

        bytes[19] = 0b0101;
        state.observe_profile(&bytes, 22);
        assert_eq!(state.paddles(Instant::now()), 0b0101);
        bytes[19] = 0;
        state.observe_profile(&bytes, 23);
        assert_eq!(state.paddles(Instant::now()), 0b0101);
        assert_eq!(state.paddles(Instant::now() + Duration::from_secs(1)), 0);
    }

    #[test]
    fn repeated_reports_count_one_press_until_release() {
        let state = ReportContext::new(Rc::default(), 0, 0);
        let pressed = report(0x42);
        for bytes in [pressed, pressed, report(1), pressed] {
            state.observe(&bytes, 1);
        }
        assert_eq!(state.keys.get().last, Some(9));
        assert_eq!(state.keys.get().count(9), 1);
        state.observe(&report(0), 2);
        state.observe(&pressed, 3);
        assert_eq!(state.keys.get().count(9), 2);
    }

    #[test]
    fn handles_simultaneous_keys_and_preserves_held_keys_when_counters_reset() {
        let state = ReportContext::new(Rc::default(), 0, 0);
        state.observe(&report(0x42), 1);
        let simultaneous = [5, 0, 0, 0x42, 0x45, 0x45, 0, 0, 0];
        state.observe(&simultaneous, 2);
        assert_eq!(state.keys.get().count(9), 1);
        assert_eq!(state.keys.get().count(12), 1);
        state.keys.set(Keys::default());
        state.observe(&simultaneous, 2);
        assert_eq!(state.keys.get(), Keys::default());
        state.observe(&report(0x42), 3);
        state.observe(&simultaneous, 4);
        assert_eq!(state.keys.get().count(12), 1);
    }
    #[test]
    fn first_report_after_focus_never_counts_a_key_already_held_in_background() {
        let f9 = 1 << 8;
        let f10 = 1 << 9;
        for (values, first_f10) in [
            (vec![(f9, 30, 1), (f10, 35, 0)], 1),
            (vec![(f9, 10, 0), (f10, 0, 0)], 0),
            (vec![], 0),
        ] {
            let baseline = Baseline::from_values(20, values.into_iter());
            let resumed = ReportContext::new(Rc::default(), baseline.held, 20);
            resumed.observe(&[5, 0, 0, 0x42, 0x43, 0, 0, 0, 0], 40);
            assert_eq!(resumed.keys.get().count(9), 0);
            assert_eq!(resumed.keys.get().count(10), first_f10);
            resumed.observe(&report(0), 19); // stale queued release
            resumed.observe(&report(0x42), 42);
            assert_eq!(resumed.keys.get().count(9), 0);
            resumed.observe(&report(0), 45);
            resumed.observe(&report(0x42), 50);
            assert_eq!(resumed.keys.get().count(9), 1);
        }
    }

    #[test]
    fn multiple_devices_always_suspend_the_hid_tester() {
        let mut hid = BluetoothHid::default();
        assert_eq!(hid.poll(Devices::Multiple).status, Status::MultipleDevices);
        assert_eq!(hid.poll(Devices::None).status, Status::Disconnected);
        assert_eq!(hid.poll(Devices::One(7)).status, Status::Paused);
        assert_eq!(hid.poll(Devices::Multiple).status, Status::MultipleDevices);
    }

    #[test]
    fn permission_state_stays_visible_in_settings_until_the_device_changes() {
        for (before, inactive) in [
            (Status::PermissionNeeded, Status::PermissionNeeded),
            (Status::PermissionPending, Status::PermissionPending),
            (Status::PermissionDenied, Status::PermissionDenied),
            (
                Status::PermissionGrantedButBlocked,
                Status::PermissionGrantedButBlocked,
            ),
            (Status::Listening, Status::Paused),
            (Status::Synchronizing, Status::Paused),
        ] {
            let mut hid = BluetoothHid {
                status: before,
                last_device: Some(7),
                ..Default::default()
            };
            hid.set_window_active(false);
            assert_eq!(hid.poll(Devices::One(7)).status, inactive);
            assert_eq!(hid.poll(Devices::One(7)).status, inactive);
            assert_eq!(hid.poll(Devices::One(8)).status, Status::Paused);
            assert_eq!(hid.poll(Devices::None).status, Status::Disconnected);
        }
    }
}
