//! GIP frames and USB input reports from the captures in UPSTREAM-PROTOCOL.md.
use anyhow::{Result, ensure};

pub(crate) const CONFIG: u8 = 0x4d;
pub(crate) const POWER: u8 = 0x05;
pub(crate) const SYSTEM: u8 = 0x20;
pub(crate) const NEEDS_ACK: u8 = 0x10;
pub(crate) const WRITE: u8 = 1;
pub(crate) const READ: u8 = 2;
pub(crate) const COMMIT: u8 = 3;
pub(crate) const INIT: u8 = 7;

pub(crate) fn frame(command: u8, flags: u8, sequence: u8, payload: &[u8]) -> Vec<u8> {
    assert!(payload.len() <= 0x7f);
    let mut bytes = Vec::with_capacity(payload.len() + 4);
    bytes.extend_from_slice(&[command, flags, sequence, payload.len() as u8]);
    bytes.extend_from_slice(payload);
    bytes
}

pub(crate) struct Packet<'a> {
    pub(crate) command: u8,
    flags: u8,
    sequence: u8,
    pub(crate) frame_size: usize,
    pub(crate) payload: &'a [u8],
}

impl<'a> Packet<'a> {
    pub(crate) fn parse(bytes: &'a [u8]) -> Result<Self> {
        use crate::gip::frame::{FLAG_INIT_FRAG, Header};
        let header = Header::parse(bytes).ok_or_else(|| anyhow::anyhow!("Неполный кадр GIP"))?;
        ensure!(
            header.total_or_offset.is_none() && bytes[1] & FLAG_INIT_FRAG == 0,
            "Fragmented configuration/input report"
        );
        Ok(Self {
            command: bytes[0],
            flags: bytes[1],
            sequence: bytes[2],
            frame_size: header.payload.end,
            payload: &bytes[header.payload],
        })
    }

    pub(crate) fn ack(&self) -> Option<Vec<u8>> {
        (self.flags & NEEDS_ACK != 0).then(|| {
            frame(
                1,
                SYSTEM,
                self.sequence,
                &[
                    0,
                    self.command,
                    self.flags & SYSTEM,
                    self.payload.len() as u8,
                    0,
                    0,
                    0,
                    0,
                    0,
                ],
            )
        })
    }

    pub(crate) fn is_input(&self) -> bool {
        // Input reports are external, unfragmented messages from the controller.
        self.flags & (SYSTEM | 0xc0) == 0
    }

    pub(crate) fn guide_pressed(&self) -> Option<u8> {
        match self.payload {
            [pressed @ (0 | 1), 0x5b]
                if self.command == 0x07 && self.flags & (SYSTEM | 0xc0) == SYSTEM =>
            {
                Some(*pressed)
            }
            _ => None,
        }
    }

    // Device and host sequence numbers are independent. Only op and page correlate the reply.
    pub(crate) fn answers(&self, request: &[u8]) -> bool {
        !request.is_empty()
            && self.command == CONFIG
            && self.payload.first() == request.first()
            && (!matches!(request[0], READ | WRITE) || self.payload.get(2) == request.get(1))
    }
}

pub(crate) fn valid_commit(payload: &[u8]) -> bool {
    matches!(payload, [COMMIT, 0x00 | 0x80, 0x20 | 0x22 | 0x24])
}

// The source CLI's decoder is retained for a future wired tester. Face buttons are
// remapped outputs. The independent nibble at offset 14 identifies the physical paddles.
#[allow(dead_code)]
pub(crate) fn pressed_from_input(payload: &[u8]) -> Vec<&'static str> {
    const FACE: &[(u8, &str)] = &[
        (0x10, "A"),
        (0x20, "B"),
        (0x40, "X"),
        (0x80, "Y"),
        (4, "Menu"),
        (8, "View"),
    ];
    const PAD: &[(u8, &str)] = &[
        (1, "Up"),
        (2, "Down"),
        (4, "Left"),
        (8, "Right"),
        (16, "LB"),
        (32, "RB"),
        (64, "LS"),
        (128, "RS"),
    ];
    const PADDLES: &[(u8, &str)] = &[(1, "P1"), (2, "P2"), (4, "P3"), (8, "P4")];
    fn add(pressed: &mut Vec<&'static str>, bits: u8, names: &[(u8, &'static str)]) {
        pressed.extend(
            names
                .iter()
                .filter_map(|&(bit, name)| (bits & bit != 0).then_some(name)),
        );
    }
    let mut pressed = Vec::new();
    if let [face, pad, ..] = *payload {
        add(&mut pressed, face, FACE);
        add(&mut pressed, pad, PAD);
    }
    if let [_, _, l0, l1, r0, r1, ..] = *payload {
        if u16::from_le_bytes([l0, l1]) > 100 {
            pressed.push("LT");
        }
        if u16::from_le_bytes([r0, r1]) > 100 {
            pressed.push("RT");
        }
    }
    if let Some(bits) = payload.get(14) {
        add(&mut pressed, *bits, PADDLES);
    }
    pressed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_paddle_mapped_to_b_can_be_distinguished_from_face_b() {
        let mut report = [0u8; 19];
        report[..5].copy_from_slice(&[0x20, 0, 42, 15, 0x20]);
        let face = Packet::parse(&report).unwrap();
        assert_eq!(pressed_from_input(face.payload), ["B"]);
        report[18] = 1;
        let paddle = Packet::parse(&report).unwrap();
        assert_eq!(pressed_from_input(paddle.payload), ["B", "P1"]);
        report[18] = 0b1110;
        assert_eq!(
            pressed_from_input(Packet::parse(&report).unwrap().payload),
            ["B", "P2", "P3", "P4"]
        );
    }

    #[test]
    fn frame_length_rejects_truncation_and_excludes_usb_padding() {
        assert!(Packet::parse(&[CONFIG, 0x80, 0, 2, 0, INIT, 0]).is_err());
        let extended = Packet::parse(&[CONFIG, 0, 0, 0x82, 0, INIT, 0]).unwrap();
        assert_eq!(extended.frame_size, 7);
        assert_eq!(extended.payload, [INIT, 0]);
        assert!(Packet::parse(&[CONFIG, 0, 0, 3, INIT, 0]).is_err());
        assert!(Packet::parse(&[CONFIG, 0, 0]).is_err());
        assert_eq!(
            Packet::parse(&[CONFIG, 0, 0, 2, INIT, 0, 0, 0])
                .unwrap()
                .payload,
            [INIT, 0]
        );
    }
}
