use serde::{Deserialize, Serialize};

pub(crate) const MAX_PACKAGE_SIZE: u64 = 16 * 1024 * 1024;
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
