use serde::{Deserialize, Serialize};

pub(crate) const MAX_PACKAGE_SIZE: u64 = 16 * 1024 * 1024;
// Both binaries must opt in. Production builds only compare versions until
// the complete update/reconnect sequence is validated on DELP hardware.
pub(crate) const INSTALL_ENABLED: bool = cfg!(feature = "experimental-firmware-install");
pub(crate) type Version = [u16; 4];

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Request {
    pub(crate) path: String,
    pub(crate) sha256: String,
    pub(crate) version: Version,
    pub(crate) serial: String,
    pub(crate) approved: Option<Vec<Component>>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct Component {
    pub(crate) id: u32,
    pub(crate) installed: Version,
    pub(crate) available: Version,
}

// This one-way channel is informational. It cannot authorize installation,
// acknowledge a write, or indicate success. Only verified readback can do that.
pub(crate) const PROGRESS_SOCKET: &str = "progress.sock";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Progress {
    CheckingVersions,
    Component { id: u32, done: u32, total: u32 },
    Restarting,
    Reconnected,
    RetryingRead,
    Verifying,
}
