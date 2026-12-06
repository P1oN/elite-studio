//! Fixed-width messages from the verified USB helper to the app.
pub(crate) const GAMEPAD_BYTES: usize = 14;
pub(crate) const READY: u8 = 0xff;
pub(crate) const PADDLES: u8 = 0x0c;
pub(crate) const GAMEPAD: u8 = 0x20;
pub(crate) const GUIDE: u8 = 0x07;
pub(crate) const PROFILE_SLOT: u8 = 0xf0;

pub(crate) type Message = [u8; 1 + GAMEPAD_BYTES];
