//! Live controller reports. This path has no profile commands.
#[path = "../../src/usb_paddles/wire.rs"]
mod wire;

use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    time::Duration,
};

use anyhow::{Context, Result};

use crate::{
    device::{InterruptIo, usb::Native},
    diagnostics::{event, timed},
    protocol::{POWER, Packet, SYSTEM, frame},
};

const READ_INTERVAL: Duration = Duration::from_millis(100);

pub(crate) fn run(socket: &str) -> Result<()> {
    // Connect before claiming the interface so a stopped or closed GUI cannot start a capture.
    let mut channel = UnixStream::connect(socket).context("Connect to the USB monitor")?;
    channel.set_nonblocking(true)?;
    if peer_stopped(&mut channel)? {
        return Ok(());
    }

    let mut device = timed("usb.input_open", 0, Native::open)?;
    let result = receive(&mut device, &mut channel).or_else(|error| {
        if error.downcast_ref::<io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            )
        }) {
            Ok(())
        } else {
            Err(error)
        }
    });
    let release = device.release();
    result.and(release)
}

fn peer_stopped(channel: &mut UnixStream) -> io::Result<bool> {
    // EOF is stop. There are no commands from the GUI to the privileged helper.
    match channel.read(&mut [0]) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error),
    }
}

fn receive(io: &mut impl InterruptIo, channel: &mut UnixStream) -> Result<()> {
    if peer_stopped(channel)? {
        return Ok(());
    }
    // Wake the GIP input endpoint after macOS releases it. Only POWER and
    // transport acknowledgements are sent by the monitor.
    io.write(&frame(POWER, SYSTEM, 1, &[0]))?;
    send(channel, wire::READY, &[])?;
    let mut bytes = [0; 64];
    let mut decoder = PaddleReports::default();
    let mut last_gamepad = None;
    let mut last_slot = None;
    while !peer_stopped(channel)? {
        let Some(size) = io.read_reports(&mut bytes, READ_INTERVAL)? else {
            continue;
        };
        let mut transfer = &bytes[..size];
        while let Ok(packet) = Packet::parse(transfer) {
            if let Some(ack) = packet.ack() {
                io.write(&ack)?;
            }
            if packet.command == wire::GAMEPAD
                && packet.is_input()
                && let Some(state) = packet.payload.first_chunk::<{ wire::GAMEPAD_BYTES }>()
                && last_gamepad.replace(*state) != Some(*state)
            {
                send(channel, wire::GAMEPAD, state)?;
            }
            if let Some(pressed) = packet.guide_pressed() {
                send(channel, wire::GUIDE, &[pressed])?;
            }
            if let Some(slot) = profile_slot(&packet)
                && last_slot.replace(slot) != Some(slot)
            {
                event(
                    "usb.input_profile",
                    "slot",
                    Duration::ZERO,
                    usize::from(slot),
                );
                send(channel, wire::PROFILE_SLOT, &[slot])?;
            }
            if let Some(held) = decoder.observe(&packet) {
                send(channel, wire::PADDLES, &[held])?;
            }
            transfer = &transfer[4 + packet.payload.len()..];
        }
    }
    Ok(())
}

fn profile_slot(packet: &Packet<'_>) -> Option<u8> {
    // The split Elite 2 report carries the hardware profile next to the paddle mask.
    // The combined 0x20 report has different layouts and is not used to infer it.
    if packet.command == 0x0c
        && packet.is_input()
        && packet.payload.len() == 17
        && let [.., slot @ 0..=3, _trigger_mode] = packet.payload
    {
        return Some(*slot);
    }
    None
}

fn send(channel: &mut UnixStream, kind: u8, payload: &[u8]) -> io::Result<()> {
    channel.write_all(&message(kind, payload))
}

fn message(kind: u8, payload: &[u8]) -> wire::Message {
    let mut bytes = [0; 1 + wire::GAMEPAD_BYTES];
    bytes[0] = kind;
    bytes[1..1 + payload.len()].copy_from_slice(payload);
    bytes
}

#[derive(Default)]
struct PaddleReports {
    unmapped: bool,
    held: Option<u8>,
}

impl PaddleReports {
    fn observe(&mut self, packet: &Packet<'_>) -> Option<u8> {
        if !packet.is_input() {
            return None;
        }
        let first_unmapped = !self.unmapped && packet.command == 0x0c;
        let offset = match (packet.command, packet.payload.len()) {
            (0x0c, 17) => {
                self.unmapped = true;
                14
            }
            (0x20, 15 | 34 | 47) if !self.unmapped => 14,
            (0x20, 46) if !self.unmapped => 18,
            _ => return None,
        };
        if self.held.is_none() || first_unmapped {
            event(
                "usb.input_format",
                if self.unmapped {
                    "unmapped"
                } else {
                    "combined"
                },
                Duration::ZERO,
                packet.payload.len(),
            );
        }
        let held = packet.payload[offset] & 0x0f;
        (self.held.replace(held) != Some(held)).then_some(held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::VecDeque, net::Shutdown};

    #[test]
    fn monitor_relays_buttons_and_paddles_and_only_sends_power_and_transport_ack() {
        struct Input {
            controller: VecDeque<Vec<u8>>,
            sent: Vec<Vec<u8>>,
            gui: UnixStream,
        }

        impl InterruptIo for Input {
            fn read(&mut self, buffer: &mut [u8; 64], _: Duration) -> Result<Option<usize>> {
                let Some(bytes) = self.controller.pop_front() else {
                    self.gui.shutdown(Shutdown::Write)?;
                    return Ok(None);
                };
                buffer[..bytes.len()].copy_from_slice(&bytes);
                Ok(Some(bytes.len()))
            }

            fn write(&mut self, bytes: &[u8]) -> Result<()> {
                self.sent.push(bytes.to_vec());
                Ok(())
            }
        }

        let (gui, mut helper) = UnixStream::pair().unwrap();
        helper.set_nonblocking(true).unwrap();
        let announce = frame(0x02, SYSTEM | crate::protocol::NEEDS_ACK, 5, &[]);
        let mut payload = [0; 17];
        payload[14] = 0b1001;
        payload[15] = 3;
        let press = frame(0x0c, 0, 6, &payload);
        payload[14] = 0;
        let release = frame(0x0c, 0, 7, &payload);
        let mut buttons = [0; 47];
        buttons[0] = 0x10;
        let face_press = frame(0x20, 0, 8, &buttons);
        let guide_press = frame(0x07, SYSTEM, 9, &[1, 0x5b]);
        payload[15] = 2;
        let profile_change = frame(0x0c, 0, 10, &payload);
        payload[15] = 0xff;
        let invalid_profile = frame(0x0c, 0, 11, &payload);
        payload[15] = 0;
        let default_profile = frame(0x0c, 0, 12, &payload);
        let mut input = Input {
            controller: [
                announce.clone(),
                press,
                release,
                face_press,
                guide_press,
                profile_change,
                invalid_profile,
                default_profile,
            ]
            .into(),
            sent: Vec::new(),
            gui,
        };

        receive(&mut input, &mut helper).unwrap();
        drop(helper);
        let mut reports = Vec::new();
        input.gui.read_to_end(&mut reports).unwrap();
        assert_eq!(
            reports,
            [
                message(wire::READY, &[]),
                message(wire::PROFILE_SLOT, &[3]),
                message(wire::PADDLES, &[0b1001]),
                message(wire::PADDLES, &[0]),
                message(wire::GAMEPAD, &buttons[..wire::GAMEPAD_BYTES]),
                message(wire::GUIDE, &[1]),
                message(wire::PROFILE_SLOT, &[2]),
                message(wire::PROFILE_SLOT, &[0]),
            ]
            .concat(),
        );
        assert_eq!(
            input.sent,
            [
                frame(POWER, SYSTEM, 1, &[0]),
                Packet::parse(&announce).unwrap().ack().unwrap(),
            ]
        );
    }

    #[test]
    fn unmapped_report_supersedes_combined_reports_and_only_emits_changes() {
        let mut decoder = PaddleReports::default();
        let mut report = [0; 21];
        report[..4].copy_from_slice(&[0x20, 0, 0, 17]);
        report[18] = 0xf1;
        assert_eq!(decoder.observe(&Packet::parse(&report).unwrap()), None);
        report[3] = 15;
        assert_eq!(decoder.observe(&Packet::parse(&report).unwrap()), Some(1));
        report[0] = 0x0c;
        report[3] = 17;
        report[18] = 0x06;
        assert_eq!(decoder.observe(&Packet::parse(&report).unwrap()), Some(6));
        assert_eq!(decoder.observe(&Packet::parse(&report).unwrap()), None);
        report[0] = 0x20;
        report[3] = 15;
        report[18] = 0;
        assert_eq!(decoder.observe(&Packet::parse(&report).unwrap()), None);
        report[0] = 0x0c;
        report[3] = 17;
        report[1] = SYSTEM;
        assert_eq!(decoder.observe(&Packet::parse(&report).unwrap()), None);
        report[1] = 0;
        assert_eq!(decoder.observe(&Packet::parse(&report).unwrap()), Some(0));
        assert!(Packet::parse(&report[..19]).is_err());
    }
}
