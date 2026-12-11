use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver},
};

use anyhow::Result;

use crate::{
    tester::{ControllerButton, ControllerPress},
    transport,
};

const GUIDE_BUTTON: u32 = 1 << 16;
const LEFT_TRIGGER: u32 = 1 << 17;
const RIGHT_TRIGGER: u32 = 1 << 18;
const BUTTONS: [(u32, &str); 17] = [
    (0x0010, "A"),
    (0x0020, "B"),
    (0x0040, "X"),
    (0x0080, "Y"),
    (0x1000, "LB"),
    (0x2000, "RB"),
    (LEFT_TRIGGER, "LT"),
    (RIGHT_TRIGGER, "RT"),
    (0x0004, "Menu"),
    (0x0008, "View"),
    (GUIDE_BUTTON, "Xbox"),
    (0x0100, "D-pad ↑"),
    (0x0200, "D-pad ↓"),
    (0x0400, "D-pad ←"),
    (0x0800, "D-pad →"),
    (0x4000, "LS"),
    (0x8000, "RS"),
];

#[derive(Default)]
pub(crate) struct UsbGamepad {
    held: u32,
    gamepad_seen: bool,
    guide_seen: bool,
    initial_buttons: u32,
    pub(crate) axes: [f32; 6],
    pub(crate) count: u64,
}

impl UsbGamepad {
    pub(crate) fn pressed(&self) -> impl Iterator<Item = &'static str> {
        BUTTONS
            .into_iter()
            .filter(move |(mask, _)| self.held & mask != 0)
            .map(|(_, name)| name)
    }

    fn observe(&mut self, payload: [u8; wire::GAMEPAD_BYTES]) -> Option<ControllerPress> {
        let ([buttons, lt, rt, lx, ly, rx, ry], []) = payload.as_chunks::<2>() else {
            unreachable!()
        };
        let lt = u16::from_le_bytes(*lt).min(1023);
        let rt = u16::from_le_bytes(*rt).min(1023);
        let stick = |bytes| f32::from(i16::from_le_bytes(bytes)) / 32768.;
        self.axes = [
            stick(*lx),
            stick(*ly),
            stick(*rx),
            stick(*ry),
            f32::from(lt) / 1023.,
            f32::from(rt) / 1023.,
        ];
        let mask = u32::from(u16::from_le_bytes(*buttons) & 0xfffc)
            | (self.held & GUIDE_BUTTON)
            | if lt > 100 { LEFT_TRIGGER } else { 0 }
            | if rt > 100 { RIGHT_TRIGGER } else { 0 };
        if !std::mem::replace(&mut self.gamepad_seen, true) {
            self.initial_buttons |= mask & !GUIDE_BUTTON;
            self.held = mask;
            return None;
        }
        self.update_buttons(mask)
    }

    fn guide(&mut self, pressed: bool) -> Option<ControllerPress> {
        let mask = (self.held & !GUIDE_BUTTON) | if pressed { GUIDE_BUTTON } else { 0 };
        if !std::mem::replace(&mut self.guide_seen, true) {
            self.initial_buttons |= mask & GUIDE_BUTTON;
            self.held = mask;
            return None;
        }
        self.update_buttons(mask)
    }

    fn update_buttons(&mut self, held: u32) -> Option<ControllerPress> {
        let pressed = held & !std::mem::replace(&mut self.held, held);
        let mut last = None;
        for (mask, name) in BUTTONS {
            if pressed & mask != 0 {
                self.count = self.count.saturating_add(1);
                last = Some(ControllerPress {
                    button: ControllerButton::UsbButton(name),
                    count: self.count,
                });
            }
        }
        last
    }
}

#[derive(Default)]
pub(crate) struct UsbPaddles {
    capture: Option<Capture>,
    initial_paddles: Option<u8>,
    pub(crate) counts: [u64; 4],
    pub(crate) held: u8,
    pub(crate) ready: bool,
    pub(crate) reports_seen: bool,
    pub(crate) profile_slot: Option<u8>,
    pub(crate) error: Option<String>,
    pub(crate) gamepad: UsbGamepad,
}

struct Capture {
    reports: Receiver<wire::Message>,
    stop: Arc<AtomicBool>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

const MAX_REPORTS: usize = 512;

impl UsbPaddles {
    // A switch already down in its first report might be a real first
    // press. Report it separately since no preceding release was observed.
    pub(crate) fn initial_holds(&self) -> Vec<&'static str> {
        BUTTONS
            .into_iter()
            .filter(|(mask, _)| self.gamepad.initial_buttons & mask != 0)
            .map(|(_, name)| name)
            .chain(
                crate::profile_editor::PADDLES
                    .into_iter()
                    .enumerate()
                    .filter(|(i, _)| self.initial_paddles.unwrap_or_default() & (1 << i) != 0)
                    .map(|(_, name)| name),
            )
            .collect()
    }

    pub(crate) fn running(&self) -> bool {
        self.capture.is_some()
    }

    pub(crate) fn stopping(&self) -> bool {
        self.capture
            .as_ref()
            .is_some_and(|capture| capture.stop.load(Ordering::Relaxed))
    }

    pub(crate) fn start(&mut self) -> impl FnOnce() -> Result<()> + Send + 'static {
        let (sender, reports) = mpsc::sync_channel(MAX_REPORTS);
        let stop = Arc::new(AtomicBool::new(false));
        *self = Self {
            capture: Some(Capture {
                reports,
                stop: stop.clone(),
            }),
            ..Self::default()
        };
        move || transport::monitor_usb(&stop, sender)
    }

    pub(crate) fn stop(&self) {
        if let Some(capture) = &self.capture {
            capture.stop.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn complete(&mut self, result: Result<()>) {
        self.capture = None;
        self.ready = false;
        self.held = 0;
        self.profile_slot = None;
        self.gamepad.held = 0;
        self.error = result.err().map(|error| format!("{error:#}"));
    }

    pub(crate) fn poll(&mut self) -> (bool, Option<ControllerPress>) {
        let Some(capture) = &self.capture else {
            return (false, None);
        };
        let display = |state: &Self| {
            (
                state.ready,
                state.reports_seen,
                state.held,
                state.profile_slot,
                state.gamepad.held,
                state.gamepad.initial_buttons,
                state.initial_paddles,
                crate::input::displayed_axes(state.gamepad.axes),
            )
        };
        let before = display(self);
        let mut last = None;
        for [kind, payload @ ..] in capture.reports.try_iter().take(MAX_REPORTS) {
            match kind {
                wire::READY => self.ready = true,
                wire::GAMEPAD => {
                    self.reports_seen = true;
                    last = self.gamepad.observe(payload).or(last);
                }
                wire::GUIDE => {
                    self.reports_seen = true;
                    last = self.gamepad.guide(payload[0] != 0).or(last);
                }
                wire::PROFILE_SLOT if payload[0] <= 3 => {
                    self.reports_seen = true;
                    self.profile_slot = Some(payload[0]);
                }
                wire::PADDLES => {
                    self.reports_seen = true;
                    let held = payload[0] & 0x0f;
                    if self.initial_paddles.is_none() {
                        self.initial_paddles = Some(held);
                        self.held = held;
                    }
                    let pressed = held & !std::mem::replace(&mut self.held, held);
                    let mut paddle = None;
                    for (index, count) in self.counts.iter_mut().enumerate() {
                        if pressed & (1 << index) != 0 {
                            *count = count.saturating_add(1);
                            paddle = Some(index);
                        }
                    }
                    if let Some(index) = paddle {
                        last = Some(ControllerPress {
                            button: ControllerButton::UsbPaddle(index),
                            count: self.counts.into_iter().fold(0, u64::saturating_add),
                        });
                    }
                }
                _ => continue,
            }
        }
        (last.is_some() || before != display(self), last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_buttons_count_edges_and_update_axes_independently_of_paddles() {
        let (sender, reports) = mpsc::channel();
        let mut input = UsbPaddles {
            capture: Some(Capture {
                reports,
                stop: Arc::default(),
            }),
            ..UsbPaddles::default()
        };
        let mut button_report = wire::Message::default();
        button_report[0] = wire::GAMEPAD;
        sender.send(button_report).unwrap();
        button_report[1] = 0x10;
        button_report[3..5].copy_from_slice(&1023u16.to_le_bytes());
        button_report[7..9].copy_from_slice(&i16::MIN.to_le_bytes());
        sender.send(button_report).unwrap();
        sender.send(button_report).unwrap();
        let (_, press) = input.poll();
        assert_eq!(input.gamepad.count, 2);
        assert_eq!(press.unwrap().button, ControllerButton::UsbButton("LT"));
        assert_eq!(input.gamepad.pressed().collect::<Vec<_>>(), ["A", "LT"]);
        assert_eq!(input.gamepad.axes, [-1., 0., 0., 0., 1., 0.]);
        assert_eq!(input.counts, [0; 4]);

        let mut paddle_report = wire::Message::default();
        paddle_report[0] = wire::PADDLES;
        sender.send(paddle_report).unwrap();
        paddle_report[1] = 8;
        sender.send(paddle_report).unwrap();
        let (_, press) = input.poll();
        assert_eq!(press.unwrap().button, ControllerButton::UsbPaddle(3));
        assert_eq!(input.counts, [0, 0, 0, 1]);
        assert_eq!(input.gamepad.count, 2);

        let mut guide = wire::Message::default();
        guide[0] = wire::GUIDE;
        sender.send(guide).unwrap();
        guide[1] = 1;
        sender.send(guide).unwrap();
        let (_, press) = input.poll();
        assert_eq!(press.unwrap().button, ControllerButton::UsbButton("Xbox"));
        assert_eq!(input.gamepad.count, 3);

        let mut profile = wire::Message::default();
        profile[0] = wire::PROFILE_SLOT;
        for slot in [2, 0] {
            profile[1] = slot;
            sender.send(profile).unwrap();
            assert_eq!(input.poll(), (true, None));
            assert_eq!(input.profile_slot, Some(slot));
        }
        input.complete(Ok(()));
        assert_eq!(input.profile_slot, None);
    }

    #[test]
    fn already_held_inputs_are_visible_but_not_counted_as_edges() {
        let (tx, reports) = mpsc::channel();
        let mut input = UsbPaddles {
            capture: Some(Capture {
                reports,
                stop: Arc::default(),
            }),
            ..Default::default()
        };
        let mut msg = wire::Message::default();
        for (kind, mask) in [(wire::PADDLES, 1), (wire::GAMEPAD, 16), (wire::GUIDE, 1)] {
            msg[0] = kind;
            msg[1] = mask;
            tx.send(msg).unwrap();
        }
        assert_eq!(input.poll(), (true, None));
        assert_eq!(input.initial_holds(), ["A", "Xbox", "P1"]);
        assert_eq!(input.held, 1);
        assert_eq!(input.counts, [0; 4]);
        assert_eq!(input.gamepad.count, 0);
        msg[0] = wire::PADDLES;
        for mask in [0, 1, 1] {
            msg[1] = mask;
            tx.send(msg).unwrap();
        }
        assert!(input.poll().1.is_some());
        assert_eq!(input.counts, [1, 0, 0, 0]);
    }

    #[test]
    fn review_latest_raw_press_uses_arrival_order() {
        let (tx, reports) = mpsc::channel();
        let mut input = UsbPaddles {
            capture: Some(Capture {
                reports,
                stop: Arc::default(),
            }),
            ..Default::default()
        };
        let mut msg = wire::Message::default();
        for kind in [wire::PADDLES, wire::GAMEPAD] {
            msg[0] = kind;
            tx.send(msg).unwrap();
        }
        msg[0] = wire::PADDLES;
        msg[1] = 1;
        tx.send(msg).unwrap();
        msg[0] = wire::GAMEPAD;
        msg[1] = 0x10;
        tx.send(msg).unwrap();
        let (_, press) = input.poll();
        assert_eq!(press.unwrap().button, ControllerButton::UsbButton("A"));
    }
    #[test]
    fn cycle2_usb_jitter_preserves_samples_without_repainting() {
        let (tx, reports) = mpsc::channel();
        let mut input = UsbPaddles {
            capture: Some(Capture {
                reports,
                stop: Arc::default(),
            }),
            ..Default::default()
        };
        let mut report = wire::Message::default();
        report[0] = wire::GAMEPAD;
        tx.send(report).unwrap();
        assert!(input.poll().0);
        report[7] = 1;
        tx.send(report).unwrap();
        assert!(!input.poll().0);
        assert!(input.gamepad.axes[0] > 0.);
        for raw in [2621i16, 2622] {
            report[7..9].copy_from_slice(&raw.to_le_bytes());
            tx.send(report).unwrap();
            assert!(input.poll().0);
        }
        report[1] = 0x10;
        tx.send(report).unwrap();
        assert!(input.poll().0);
    }
}
pub(crate) mod wire;
