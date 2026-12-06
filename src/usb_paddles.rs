use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    time::Duration,
};

use anyhow::Result;

use crate::{
    diagnostics::event,
    profile_editor::PADDLES,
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
        self.update_buttons(mask)
    }

    fn guide(&mut self, pressed: bool) -> Option<ControllerPress> {
        let mask = (self.held & !GUIDE_BUTTON) | if pressed { GUIDE_BUTTON } else { 0 };
        self.update_buttons(mask)
    }

    fn update_buttons(&mut self, held: u32) -> Option<ControllerPress> {
        let pressed = held & !std::mem::replace(&mut self.held, held);
        let mut last = None;
        for (mask, name) in BUTTONS {
            if pressed & mask != 0 {
                self.count = self.count.saturating_add(1);
                event(
                    "usb.input_button",
                    name,
                    Duration::ZERO,
                    self.count as usize,
                );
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

impl UsbPaddles {
    pub(crate) fn running(&self) -> bool {
        self.capture.is_some()
    }

    pub(crate) fn stopping(&self) -> bool {
        self.capture
            .as_ref()
            .is_some_and(|capture| capture.stop.load(Ordering::Relaxed))
    }

    pub(crate) fn start(&mut self) -> impl FnOnce() -> Result<()> + Send + 'static {
        let (sender, reports) = mpsc::channel();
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
        let mut changed = false;
        let mut paddle = None;
        let mut gamepad = None;
        for [kind, payload @ ..] in capture.reports.try_iter() {
            match kind {
                wire::READY => self.ready = true,
                wire::GAMEPAD => {
                    self.reports_seen = true;
                    gamepad = self.gamepad.observe(payload).or(gamepad);
                }
                wire::GUIDE => {
                    self.reports_seen = true;
                    gamepad = self.gamepad.guide(payload[0] != 0).or(gamepad);
                }
                wire::PROFILE_SLOT if payload[0] <= 3 => {
                    self.reports_seen = true;
                    self.profile_slot = Some(payload[0]);
                }
                wire::PADDLES => {
                    self.reports_seen = true;
                    let held = payload[0] & 0x0f;
                    let pressed = held & !std::mem::replace(&mut self.held, held);
                    for (index, (count, name)) in self.counts.iter_mut().zip(PADDLES).enumerate() {
                        if pressed & (1 << index) != 0 {
                            *count = count.saturating_add(1);
                            paddle = Some(index);
                            event("usb.input_paddle", name, Duration::ZERO, *count as usize);
                        }
                    }
                }
                _ => continue,
            }
            changed = true;
        }
        let paddle_press = paddle.map(|index| ControllerPress {
            button: ControllerButton::UsbPaddle(index),
            count: self.counts.into_iter().fold(0, u64::saturating_add),
        });
        (changed, paddle_press.or(gamepad))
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
        paddle_report[1] = 8;
        sender.send(paddle_report).unwrap();
        let (_, press) = input.poll();
        assert_eq!(press.unwrap().button, ControllerButton::UsbPaddle(3));
        assert_eq!(input.counts, [0, 0, 0, 1]);
        assert_eq!(input.gamepad.count, 2);

        let mut guide = wire::Message::default();
        guide[0] = wire::GUIDE;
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
}
pub(crate) mod wire;
