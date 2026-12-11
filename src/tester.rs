use std::time::{Duration, Instant};

use crate::{
    bluetooth_hid::{BluetoothHid, Status, View},
    input::{GamepadInput, GamepadState},
};

pub(crate) struct PollChanges {
    pub(crate) values: bool,
    pub(crate) registry_scanned: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ControllerButton {
    Gamepad(&'static str),
    BluetoothKey(u8),
    UsbPaddle(usize),
    UsbButton(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ControllerPress {
    pub(crate) button: ControllerButton,
    pub(crate) count: u64,
}

#[derive(Default)]
struct PressIndicator {
    last: Option<ControllerPress>,
    highlight_until: Option<Instant>,
}

impl PressIndicator {
    fn update(
        &mut self,
        previous: &GamepadState,
        current: &GamepadState,
        previous_hid: View,
        hid: View,
        now: Instant,
    ) -> bool {
        let previous_last = self.last;
        let was_highlighted = self.highlight_until.is_some();
        if previous.usb.devices != current.usb.devices
            || previous.bluetooth != current.bluetooth
            || previous.gamepad_name != current.gamepad_name
            || current.press_count < previous.press_count
        {
            *self = Self::default();
        }
        if let Some(button) = current.last_pressed
            && current.press_count > 0
            && current.press_count != previous.press_count
        {
            self.last = Some(ControllerPress {
                button: ControllerButton::Gamepad(button),
                count: current.press_count,
            });
        }
        if let Some(key) = hid.keys.last
            && hid.keys.count(key) > previous_hid.keys.count(key)
        {
            self.last = Some(ControllerPress {
                button: ControllerButton::BluetoothKey(key),
                count: (1..=12).map(|n| u64::from(hid.keys.count(n))).sum(),
            });
        }
        if self.last.is_some() && self.last != previous_last {
            self.highlight_until = Some(now + Duration::from_millis(350));
        } else if self.highlight_until.is_some_and(|end| now >= end) {
            self.highlight_until = None;
        }
        self.last != previous_last || self.highlight_until.is_some() != was_highlighted
    }
}

pub(crate) struct Tester {
    gamepad: GamepadInput,
    gamepad_state: GamepadState,
    hid: BluetoothHid,
    hid_state: View,
    keys: WindowKeys,
    indicator: PressIndicator,
}

impl Tester {
    pub(crate) fn begin_usb_test(&mut self) {
        if matches!(
            self.indicator.last.map(|v| v.button),
            Some(ControllerButton::UsbButton(_) | ControllerButton::UsbPaddle(_))
        ) {
            self.indicator = PressIndicator::default();
        }
    }

    pub(crate) fn record_usb_press(&mut self, press: ControllerPress) {
        self.indicator.last = Some(press);
        self.indicator.highlight_until = Some(Instant::now() + Duration::from_millis(350));
    }

    pub(crate) fn new(window_active: bool) -> Self {
        let mut gamepad = GamepadInput::default();
        let (gamepad_state, _) = gamepad.poll();
        let mut hid = BluetoothHid::default();
        hid.set_window_active(window_active);
        let hid_state = hid.poll(gamepad_state.bluetooth);
        Self {
            gamepad,
            gamepad_state,
            hid,
            hid_state,
            keys: WindowKeys::default(),
            indicator: PressIndicator::default(),
        }
    }

    pub(crate) fn gamepad(&self) -> &GamepadState {
        &self.gamepad_state
    }

    pub(crate) fn hid(&self) -> View {
        self.hid_state
    }

    pub(crate) fn keys(&self) -> &WindowKeys {
        &self.keys
    }

    pub(crate) fn controller_press(&self) -> (Option<ControllerPress>, bool) {
        (
            self.indicator.last,
            self.indicator.highlight_until.is_some(),
        )
    }

    pub(crate) fn set_window_active(&mut self, active: bool) {
        self.hid.set_window_active(active);
        self.refresh_hid();
    }

    pub(crate) fn poll(&mut self) -> PollChanges {
        let (gamepad, registry_scanned) = self.gamepad.poll();
        let hid = self.hid.poll(gamepad.bluetooth);
        let indicator_changed = self.indicator.update(
            &self.gamepad_state,
            &gamepad,
            self.hid_state,
            hid,
            Instant::now(),
        );
        // Compare at the precision shown by Diagnostics while keeping raw samples.
        let axes_changed = crate::input::displayed_axes(gamepad.axes)
            != crate::input::displayed_axes(self.gamepad_state.axes);
        self.gamepad_state.axes = gamepad.axes;
        let changed = indicator_changed
            || axes_changed
            || gamepad != self.gamepad_state
            || hid != self.hid_state;
        self.gamepad_state = gamepad;
        self.hid_state = hid;
        PollChanges {
            values: changed,
            registry_scanned,
        }
    }

    pub(crate) fn request_hid_access(&mut self, window_active: bool) {
        if window_active && self.hid_state.status == Status::PermissionNeeded {
            self.hid.request_access();
            self.refresh_hid();
        }
    }

    pub(crate) fn reset_hid(&mut self) {
        self.hid.reset_counts();
        if matches!(
            self.indicator.last,
            Some(ControllerPress {
                button: ControllerButton::BluetoothKey(_),
                ..
            })
        ) {
            self.indicator = PressIndicator::default();
        }
        self.refresh_hid();
    }

    fn refresh_hid(&mut self) {
        let hid = self.hid.poll(self.gamepad_state.bluetooth);
        self.indicator.update(
            &self.gamepad_state,
            &self.gamepad_state,
            self.hid_state,
            hid,
            Instant::now(),
        );
        self.hid_state = hid;
    }

    pub(crate) fn record_key(&mut self, key: &str, repeated: bool, window_active: bool) -> bool {
        self.keys.record(key, repeated, window_active)
    }

    pub(crate) fn reset_keys(&mut self) {
        self.keys = WindowKeys::default();
    }
}

#[derive(Default)]
pub(crate) struct WindowKeys {
    counts: [u32; 12],
    pub(crate) last: Option<u8>,
}

impl WindowKeys {
    pub(crate) fn count(&self, key: u8) -> u32 {
        self.counts[usize::from(key - 1)]
    }

    fn record(&mut self, key: &str, repeated: bool, window_active: bool) -> bool {
        if !window_active || repeated {
            return false;
        }
        let Some(number) = key
            .strip_prefix('f')
            .and_then(|number| number.parse::<u8>().ok())
            .filter(|number| (1..=12).contains(number))
        else {
            return false;
        };
        let count = &mut self.counts[usize::from(number - 1)];
        *count = count.saturating_add(1);
        self.last = Some(number);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn released_and_repeated_taps_stay_visible_until_the_controller_changes() {
        use crate::input::Devices;
        let now = Instant::now();
        let mut indicator = PressIndicator::default();
        let mut state = GamepadState {
            bluetooth: Devices::One(1),
            ..Default::default()
        };
        let hid = View::default();
        for count in 1..=2 {
            let previous = state.clone();
            // A quick tap has already been released by the time the UI polls.
            state.last_pressed = Some("A");
            state.press_count = count;
            assert!(indicator.update(&previous, &state, hid, hid, now));
            assert!(indicator.highlight_until.is_some());
            assert!(indicator.update(&state, &state, hid, hid, now + Duration::from_secs(1)));
            assert!(indicator.highlight_until.is_none());
            assert_eq!(
                indicator.last,
                Some(ControllerPress {
                    button: ControllerButton::Gamepad("A"),
                    count
                })
            );
        }
        let mut replacement = state.clone();
        replacement.bluetooth = Devices::One(2);
        assert!(indicator.update(&state, &replacement, hid, hid, now));
        assert_eq!(indicator.last, None);
    }

    #[test]
    fn counts_only_new_function_keys_in_the_active_window() {
        let mut keys = WindowKeys::default();
        for (key, repeated, active) in [
            ("f9", false, false),
            ("f9", true, true),
            ("f13", false, true),
            ("a", false, true),
        ] {
            assert!(!keys.record(key, repeated, active));
        }
        assert_eq!(keys.last, None);
        assert!(keys.record("f9", false, true));
        assert!(keys.record("f12", false, true));
        assert_eq!(keys.count(9), 1);
        assert_eq!(keys.count(12), 1);
        assert_eq!(keys.last, Some(12));
    }
}
