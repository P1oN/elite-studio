//! UFU protocol and test endpoint from xboxctl (0BSD).
//! Source and local changes are listed in helper/UPSTREAM-FIRMWARE.md.

#[cfg(test)]
mod device;
pub(crate) mod frame;
pub(crate) mod rdhm;
pub(crate) mod ufu;
pub(crate) mod updater;
