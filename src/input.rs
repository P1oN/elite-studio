mod notifications;

use crate::diagnostics::event;
use std::ffi::CStr;
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::Bool;
use objc2_core_foundation::{CFNumber, CFRetained, CFString};
use objc2_game_controller::{
    GCController, GCControllerButtonInput, GCDevice, GCExtendedGamepad, GCProductCategoryXboxOne,
    GCXboxGamepad,
};
use objc2_io_kit::{
    IOHIDDevice, IOIteratorNext, IOObjectRelease, IORegistryEntryCreateCFProperty,
    IORegistryEntryGetRegistryEntryID, IOServiceGetMatchingServices, IOServiceMatching,
    io_object_t, kIOMainPortDefault,
};

pub const AXIS_NAMES: [&str; 6] = ["LX", "LY", "RX", "RY", "LT", "RT"];
pub(crate) fn active_axes([lx, ly, rx, ry, lt, rt]: [f32; 6]) -> [bool; 4] {
    [lx.hypot(ly), rx.hypot(ry), lt, rt].map(|v| v > 0.08)
}

// Capture both diagnostic precision and control highlights. A stick can
// cross the activation radius without changing its rounded coordinates.
pub(crate) fn displayed_axes(axes: [f32; 6]) -> ([i16; 6], [bool; 4]) {
    (axes.map(|v| (v * 100.).round() as i16), active_axes(axes))
}

const PADDLE_NAMES: [&str; 4] = ["P1", "P2", "P3", "P4"];
const MICROSOFT: i32 = 0x045e;
const ELITE_USB: i32 = 0x0b00;
const ELITE_BLE: i32 = 0x0b22;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GamepadState {
    pub gamepad_name: Option<String>,
    pub is_elite: bool,
    pub gamepad_available: bool,
    pub usb: UsbConnection,
    pub bluetooth: Devices,
    pub pressed: Vec<&'static str>,
    pub last_pressed: Option<&'static str>,
    pub press_count: u64,
    pub paddle_available: [bool; 4],
    pub axes: [f32; 6],
}

#[derive(Default)]
pub struct GamepadInput {
    gamepad: Option<Gamepad>,
    registry: RegistryState,
    notifications: Option<notifications::DeviceNotifications>,
    registry_at: Option<Instant>,
    last_notification: Option<Instant>,
    discovery_at: Option<Instant>,
}

impl GamepadInput {
    pub fn poll(&mut self) -> (GamepadState, bool) {
        assert!(MainThreadMarker::new().is_some());
        let previous_scan = self.registry_at;
        let state = autoreleasepool(|_| self.read_state());
        (state, self.registry_at != previous_scan)
    }

    fn read_state(&mut self) -> GamepadState {
        if self.registry_at.is_none() {
            self.notifications = notifications::DeviceNotifications::open();
        }
        let notified = self
            .notifications
            .as_ref()
            .is_some_and(|watch| watch.take_changed());
        if notified {
            self.last_notification = Some(Instant::now());
        }
        // A matching service can publish its identity properties after the initial notification.
        let settling = self
            .last_notification
            .is_some_and(|when| when.elapsed() < Duration::from_secs(5));
        let check_again = (self.notifications.is_none() || settling)
            && self
                .registry_at
                .is_none_or(|when| when.elapsed() >= Duration::from_millis(500));
        if notified || check_again {
            self.registry = RegistryState::scan();
            self.registry_at = Some(Instant::now());
        }

        if self
            .discovery_at
            .is_none_or(|time| time.elapsed() >= Duration::from_millis(200))
        {
            let candidate = Gamepad::discover(self.gamepad.as_ref());
            match (self.gamepad.as_ref(), candidate) {
                (Some(current), Some(candidate)) if current.matches(&candidate) => {}
                (current, Some(candidate)) => {
                    let same_device = current.is_some_and(|current| {
                        ptr::eq(&*current.controller, &*candidate.controller)
                    });
                    let history = current
                        .filter(|_| same_device)
                        .map(|current| *current.last_pressed.lock().expect("gamepad press state"))
                        .unwrap_or_default();
                    // A profile change can reuse buttons. Remove its old handlers first.
                    self.gamepad = None;
                    let gamepad = Gamepad::new(candidate, history);
                    event(
                        "input.gamepad",
                        if same_device {
                            "reconfigured"
                        } else {
                            "attached"
                        },
                        Duration::ZERO,
                        gamepad.buttons.len(),
                    );
                    self.gamepad = Some(gamepad);
                }
                (Some(_), None) => {
                    self.gamepad = None;
                    event("input.gamepad", "detached", Duration::ZERO, 0);
                }
                (None, None) => {
                    if self.discovery_at.is_none() {
                        event("input.gamepad", "waiting", Duration::ZERO, 0);
                    }
                }
            }
            self.discovery_at = Some(Instant::now());
        }

        let mut result = self
            .gamepad
            .as_mut()
            .map(Gamepad::state)
            .unwrap_or_default();
        result.usb = self.registry.usb.clone();
        result.bluetooth = self.registry.bluetooth;
        result
    }
}

type Button = (&'static str, Retained<GCControllerButtonInput>);

struct Candidate {
    controller: Retained<GCController>,
    profile: Retained<GCExtendedGamepad>,
    name: String,
    is_elite: bool,
    paddles: [Option<Retained<GCControllerButtonInput>>; 4],
}

impl Candidate {
    fn inspect(controller: Retained<GCController>) -> Option<Self> {
        // The GameController objects and their getters are used on the main thread.
        unsafe {
            if controller.isSnapshot() {
                return None;
            }
            let profile = controller.extendedGamepad()?;
            let name = controller.vendorName().map(|name| name.to_string());
            let is_xbox = name
                .as_ref()
                .is_some_and(|name| name.to_ascii_lowercase().contains("xbox"));
            let paddles = match profile.clone().downcast::<GCXboxGamepad>() {
                Ok(xbox) => [
                    xbox.paddleButton1(),
                    xbox.paddleButton2(),
                    xbox.paddleButton3(),
                    xbox.paddleButton4(),
                ],
                Err(_)
                    if is_xbox
                        || GCProductCategoryXboxOne
                            .is_some_and(|xbox| &*controller.productCategory() == xbox) =>
                {
                    [None, None, None, None]
                }
                Err(_) => return None,
            };
            let is_elite = paddles.iter().any(Option::is_some)
                || name
                    .as_ref()
                    .is_some_and(|name| name.to_ascii_lowercase().contains("elite"));
            Some(Self {
                controller,
                profile,
                name: name.unwrap_or_else(|| "Xbox Controller".into()),
                is_elite,
                paddles,
            })
        }
    }
}

struct Gamepad {
    controller: Retained<GCController>,
    profile: Retained<GCExtendedGamepad>,
    name: String,
    is_elite: bool,
    paddle_available: [bool; 4],
    buttons: Vec<Button>,
    last_pressed: Arc<Mutex<PressHistory>>,
    reported_count: u64,
}

#[derive(Clone, Copy, Default)]
struct PressHistory {
    last: Option<&'static str>,
    count: u64,
}

impl Gamepad {
    fn discover(current: Option<&Self>) -> Option<Candidate> {
        // `poll` runs on the main thread inside an autorelease pool.
        let controllers = unsafe { GCController::controllers() };
        controllers
            .iter()
            .filter_map(Candidate::inspect)
            .max_by_key(|candidate| {
                (
                    candidate.is_elite,
                    current.is_some_and(|current| current.matches(candidate)),
                )
            })
    }

    fn matches(&self, candidate: &Candidate) -> bool {
        ptr::eq(&*self.controller, &*candidate.controller)
            && ptr::eq(&*self.profile, &*candidate.profile)
            && self.paddle_available == candidate.paddles.each_ref().map(Option::is_some)
    }

    fn new(candidate: Candidate, history: PressHistory) -> Self {
        let profile = candidate.profile;
        // These are the system's extended-gamepad elements, a separate stream from window keys.
        let mut buttons = unsafe {
            let dpad = profile.dpad();
            let mut buttons = vec![
                ("A", profile.buttonA()),
                ("B", profile.buttonB()),
                ("X", profile.buttonX()),
                ("Y", profile.buttonY()),
                ("LB", profile.leftShoulder()),
                ("RB", profile.rightShoulder()),
                ("LT", profile.leftTrigger()),
                ("RT", profile.rightTrigger()),
                ("Menu", profile.buttonMenu()),
                ("D-pad ↑", dpad.up()),
                ("D-pad ↓", dpad.down()),
                ("D-pad ←", dpad.left()),
                ("D-pad →", dpad.right()),
            ];
            for (name, button) in [
                ("View", profile.buttonOptions()),
                ("Xbox", profile.buttonHome()),
                ("LS", profile.leftThumbstickButton()),
                ("RS", profile.rightThumbstickButton()),
            ] {
                if let Some(button) = button {
                    buttons.push((name, button));
                }
            }
            buttons
        };
        let paddle_available = candidate.paddles.each_ref().map(Option::is_some);
        buttons.extend(
            PADDLE_NAMES
                .into_iter()
                .zip(candidate.paddles)
                .filter_map(|(name, button)| button.map(|button| (name, button))),
        );

        let last_pressed = Arc::new(Mutex::new(history));
        for &(name, ref button) in &buttons {
            let last_pressed = Arc::clone(&last_pressed);
            let handler = RcBlock::new(
                move |_: NonNull<GCControllerButtonInput>, _: f32, pressed: Bool| {
                    if pressed.as_bool()
                        && let Ok(mut history) = last_pressed.lock()
                    {
                        history.last = Some(name);
                        history.count = history.count.saturating_add(1);
                    }
                },
            );
            // GameController copies the block; the closure captures only its own event storage.
            unsafe {
                button.setPressedChangedHandler(RcBlock::as_ptr(&handler));
            }
        }

        Self {
            controller: candidate.controller,
            profile,
            name: candidate.name,
            is_elite: candidate.is_elite,
            paddle_available,
            buttons,
            last_pressed,
            reported_count: history.count,
        }
    }

    fn state(&mut self) -> GamepadState {
        let pressed = self
            .buttons
            .iter()
            .filter_map(|(name, button)| (unsafe { button.isPressed() }).then_some(*name))
            .collect();
        let axes = unsafe {
            let left = self.profile.leftThumbstick();
            let right = self.profile.rightThumbstick();
            [
                left.xAxis().value(),
                left.yAxis().value(),
                right.xAxis().value(),
                right.yAxis().value(),
                self.profile.leftTrigger().value(),
                self.profile.rightTrigger().value(),
            ]
        };
        let history = *self.last_pressed.lock().expect("gamepad press state");
        if history.count != self.reported_count {
            self.reported_count = history.count;
            event(
                "input.gamepad_press",
                "updated",
                Duration::ZERO,
                history.count as usize,
            );
        }
        GamepadState {
            gamepad_name: Some(self.name.clone()),
            is_elite: self.is_elite,
            gamepad_available: true,
            pressed,
            axes,
            last_pressed: history.last,
            press_count: history.count,
            paddle_available: self.paddle_available,
            ..GamepadState::default()
        }
    }
}

impl Drop for Gamepad {
    fn drop(&mut self) {
        for (_, button) in &self.buttons {
            // Release this app's handler on disconnect or shutdown.
            unsafe {
                button.setPressedChangedHandler(ptr::null_mut());
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Devices {
    #[default]
    None,
    One(u64),
    Multiple,
    Unidentified,
}

impl Devices {
    pub fn present(self) -> bool {
        self != Self::None
    }

    fn from_matches(mut entries: impl Iterator<Item = RegistryHandle>) -> Self {
        let Some(entry) = entries.next() else {
            return Self::None;
        };
        if entries.next().is_some() {
            return Self::Multiple;
        }
        let mut id = 0;
        // The kernel identifies this live registry entry until disconnection.
        if unsafe { IORegistryEntryGetRegistryEntryID(entry.0, &mut id) } == 0 && id != 0 {
            Self::One(id)
        } else {
            Self::Unidentified
        }
    }
}

#[derive(Default)]
struct RegistryState {
    usb: UsbConnection,
    bluetooth: Devices,
}

impl RegistryState {
    // Inspect registry identity only. No IOHID device or input channel is opened here.
    fn scan() -> Self {
        Self {
            usb: usb_devices(),
            bluetooth: Devices::from_matches(
                services(c"IOHIDDevice").filter(|entry| is_elite_bluetooth(entry.0)),
            ),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UsbConnection {
    pub devices: Devices,
    serial: Option<Arc<str>>,
    session: Option<u64>,
}

impl UsbConnection {
    pub(crate) fn serial(&self) -> Option<&str> {
        self.serial.as_deref()
    }

    pub(crate) fn matches_helper(&self, identity: &str) -> Option<bool> {
        if identity.starts_with("serial-") {
            self.serial.as_deref().map(|serial| serial == identity)
        } else {
            self.session.map(|id| identity == format!("session-{id:x}"))
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture(id: u64, identity: &str) -> Self {
        Self {
            devices: Devices::One(id),
            serial: (!identity.is_empty()).then(|| identity.into()),
            session: None,
        }
    }
}

pub(crate) fn usb_devices() -> UsbConnection {
    let mut matches = services(c"IOUSBHostDevice").filter(|entry| {
        number(entry.0, "idVendor") == Some(MICROSOFT)
            && number(entry.0, "idProduct") == Some(ELITE_USB)
    });
    let Some(first) = matches.next() else {
        return UsbConnection::default();
    };
    if matches.next().is_some() {
        return UsbConnection {
            devices: Devices::Multiple,
            ..Default::default()
        };
    }
    let serial = registry_string(first.0, "kUSBSerialNumberString")
        .or_else(|| registry_string(first.0, "USB Serial Number"))
        .filter(|value| !value.trim().is_empty())
        .map(|serial| format!("serial-{}", hex::encode(serial.as_bytes())).into());
    let key = CFString::from_str("sessionID");
    let session = unsafe { IORegistryEntryCreateCFProperty(first.0, Some(&key), None, 0) }
        .and_then(|v| v.downcast::<CFNumber>().ok()?.as_i64())
        .map(|v| v as u64);
    UsbConnection {
        devices: Devices::from_matches(std::iter::once(first)),
        serial,
        session,
    }
}

fn is_elite_bluetooth(entry: io_object_t) -> bool {
    number(entry, "VendorID") == Some(MICROSOFT)
        && number(entry, "ProductID") == Some(ELITE_BLE)
        && number(entry, "PrimaryUsagePage") == Some(1)
        && number(entry, "PrimaryUsage") == Some(5)
        && registry_string(entry, "Transport").as_deref() == Some("Bluetooth Low Energy")
}

pub(crate) enum BluetoothDeviceError {
    Unavailable,
    MultipleDevices,
}

pub(crate) fn elite_bluetooth_device() -> Result<CFRetained<IOHIDDevice>, BluetoothDeviceError> {
    let mut matching = services(c"IOHIDDevice").filter(|entry| is_elite_bluetooth(entry.0));
    let entry = matching.next().ok_or(BluetoothDeviceError::Unavailable)?;
    if matching.next().is_some() {
        return Err(BluetoothDeviceError::MultipleDevices);
    }
    IOHIDDevice::new(None, entry.0).ok_or(BluetoothDeviceError::Unavailable)
}

struct RegistryHandle(io_object_t);

impl Drop for RegistryHandle {
    fn drop(&mut self) {
        IOObjectRelease(self.0);
    }
}

fn services(class: &CStr) -> impl Iterator<Item = RegistryHandle> {
    // IOKit consumes the matching dictionary. The iterator owns each returned handle.
    let iterator = unsafe { IOServiceMatching(class.as_ptr()) }.and_then(|matching| {
        let mut iterator = 0;
        let status = unsafe {
            IOServiceGetMatchingServices(
                kIOMainPortDefault,
                Some((&**matching).into()),
                &mut iterator,
            )
        };
        (status == 0 && iterator != 0).then(|| RegistryHandle(iterator))
    });
    std::iter::from_fn(move || {
        let entry = IOIteratorNext(iterator.as_ref()?.0);
        (entry != 0).then(|| RegistryHandle(entry))
    })
}

fn number(entry: io_object_t, key: &str) -> Option<i32> {
    let key = CFString::from_str(key);
    unsafe { IORegistryEntryCreateCFProperty(entry, Some(&key), None, 0) }?
        .downcast::<CFNumber>()
        .ok()?
        .as_i32()
}

fn registry_string(entry: io_object_t, key: &str) -> Option<String> {
    let key = CFString::from_str(key);
    let value = unsafe { IORegistryEntryCreateCFProperty(entry, Some(&key), None, 0) }?;
    Some(value.downcast::<CFString>().ok()?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rapid_press_and_release_stays_visible_after_profile_rebind() {
        autoreleasepool(|_| unsafe {
            let controller = GCController::controllerWithExtendedGamepad();
            let candidate = || Candidate {
                profile: controller.extendedGamepad().unwrap(),
                controller: controller.clone(),
                name: "Test gamepad".into(),
                is_elite: false,
                paddles: Default::default(),
            };
            let mut gamepad = Gamepad::new(candidate(), PressHistory::default());
            let button = gamepad.profile.buttonA();
            let handler = button.pressedChangedHandler().as_ref().unwrap();
            for pressed in [true, false] {
                handler.call((NonNull::from(&*button), f32::from(pressed), pressed.into()));
            }
            let state = gamepad.state();
            assert!(state.pressed.is_empty());
            assert_eq!(state.last_pressed, Some("A"));
            assert_eq!(state.press_count, 1);
            let history = *gamepad.last_pressed.lock().unwrap();
            drop(gamepad);
            let mut rebound = Gamepad::new(candidate(), history);
            assert_eq!(rebound.state(), state);
        });
    }
}
