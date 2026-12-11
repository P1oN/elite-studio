use serde::{Deserialize, Serialize};

pub type Snapshot = Vec<Profile>;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    pub page_id: String,
    pub hex: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub slot: u8,
    pub pages: Vec<Page>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Output {
    pub value: String,
    pub label: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Assignment {
    pub input: String,
    pub current: Output,
    pub options: Vec<Output>,
    pub reason: Option<String>,
    pub keyboard_reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SlotView {
    pub slot: u8,
    pub assignments: Vec<Assignment>,
    pub shift_assignments: Vec<Assignment>,
    pub keyboard_support: SupportLevel,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadResult {
    pub snapshot: Snapshot,
    pub active_slot: Option<u8>,
    pub slots: Vec<SlotView>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    pub input: String,
    pub output: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EditRequest {
    pub slot: u8,
    pub snapshot: Snapshot,
    pub edits: Vec<Edit>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Change {
    pub input: String,
    pub before: Output,
    pub after: Output,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Conflict {
    pub output: Output,
    pub inputs: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SupportLevel {
    Supported,
    ExperimentalBootstrap,
    Unsupported,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Preview {
    pub changes: Vec<Change>,
    pub conflicts: Vec<Conflict>,
    pub page_flags_changed: bool,
    pub support: SupportLevel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_restriction: Option<String>,
    pub removes_last_keyboard_reference: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceSnapshot {
    pub device_id: String,
    pub snapshot: Snapshot,
    pub active_slot: Option<u8>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyRequest {
    pub device_id: String,
    pub request: EditRequest,
}
