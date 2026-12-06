use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::Result;
use elite_profiles::{
    Assignment, Edit, EditRequest, Output, Preview, ReadResult, WRITABLE_SLOT, plan,
};

use crate::{
    diagnostics::{event, timed},
    input::{Devices, UsbConnection},
    transport::{self, LoadedProfiles, WriteError, WriteOutcome},
};

pub(crate) const PADDLES: [&str; 4] = ["P1", "P2", "P3", "P4"];
pub(crate) const TEST_KEYS: [u8; 4] = [9, 10, 8, 12];

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(crate) enum Layout {
    #[default]
    Standard,
    Shift,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum PaddleMode {
    Gamepad,
    Keyboard,
}

impl PaddleMode {
    fn index(self) -> usize {
        usize::from(self == Self::Keyboard)
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Gamepad => "pad:",
            Self::Keyboard => "key:",
        }
    }

    fn fallback_output(self, index: usize, saved: &str) -> String {
        if saved.starts_with(self.prefix()) {
            return saved.to_owned();
        }
        match self {
            Self::Gamepad => format!("pad:{}", [5, 7, 4, 6][index]),
            Self::Keyboard => format!("key:{}", TEST_KEYS[index]),
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Operation {
    Read,
    Write,
}

#[derive(Default)]
pub(crate) enum Status {
    #[default]
    NoSnapshot,
    Working(Operation),
    ReadComplete,
    PreviewReady,
    WriteVerified(PathBuf),
    #[cfg(any(debug_assertions, test))]
    DemoSaved,
    DraftReset,
    DraftChanged,
    ReadReplacedDraft,
    Failed(String),
}

// Only a transition on ProfileEditor can construct a job. Running one never retries it.
pub(crate) struct Job(Work);

enum Work {
    Read,
    Write(EditRequest, String),
}

pub(crate) struct Completion(Outcome);

enum Outcome {
    Read(Result<LoadedProfiles>),
    Write(Result<WriteOutcome, WriteError>),
}

impl Job {
    pub(crate) fn rejected(self, error: anyhow::Error) -> Completion {
        Completion(match self.0 {
            Work::Read => Outcome::Read(Err(error)),
            Work::Write(..) => Outcome::Write(Err(WriteError::BeforeWrite(error))),
        })
    }

    pub(crate) fn run(self) -> Completion {
        Completion(match self.0 {
            Work::Read => {
                event("gui.read", "start", Duration::ZERO, 0);
                Outcome::Read(timed("gui.read", 0, transport::read_profiles))
            }
            Work::Write(request, device_id) => {
                let edits = request.edits.len();
                event("gui.apply", "start", Duration::ZERO, edits);
                Outcome::Write(timed("gui.apply", edits, || {
                    transport::commit_edit(request, device_id)
                }))
            }
        })
    }
}

pub(crate) struct ProfileEditor {
    usb: UsbConnection,
    snapshot_current: bool,
    reattach_until: Option<Instant>,
    slot: u8,
    layout: Layout,
    read: Option<LoadedProfiles>,
    edits: BTreeMap<String, String>,
    paddle_drafts: [[Option<String>; PADDLES.len()]; 2],
    preview: Option<Preview>,
    confirming: bool,
    #[cfg(any(debug_assertions, test))]
    demo: bool,
    write_unverified: Option<String>,
    status: Status,
}

// Discovery stops after the second match. A reported count of 2 means two or more.
fn usb_count(devices: Devices) -> usize {
    match devices {
        Devices::None => 0,
        Devices::One(_) | Devices::Unidentified => 1,
        Devices::Multiple => 2,
    }
}

impl ProfileEditor {
    pub(crate) fn new(usb: UsbConnection) -> Self {
        event(
            "gui.usb_count",
            "initial",
            Duration::ZERO,
            usb_count(usb.devices),
        );
        Self {
            usb,
            snapshot_current: false,
            reattach_until: None,
            slot: WRITABLE_SLOT,
            layout: Layout::Standard,
            read: None,
            edits: BTreeMap::new(),
            paddle_drafts: Default::default(),
            preview: None,
            confirming: false,
            #[cfg(any(debug_assertions, test))]
            demo: false,
            write_unverified: None,
            status: Status::NoSnapshot,
        }
    }

    #[cfg(any(debug_assertions, test))]
    pub(crate) fn demo() -> Self {
        let mut editor = Self::new(UsbConnection::default());
        editor.demo = true;
        editor.read = Some(LoadedProfiles {
            read: demo_profile(),
            device_id: String::new(),
        });
        editor.snapshot_current = true;
        editor
    }

    pub(crate) fn is_demo(&self) -> bool {
        #[cfg(any(debug_assertions, test))]
        return self.demo;
        #[cfg(not(any(debug_assertions, test)))]
        false
    }

    pub(crate) fn write_unverified(&self) -> Option<&str> {
        self.write_unverified.as_deref()
    }

    pub(crate) fn change_count(&self) -> usize {
        self.edits.len()
    }

    pub(crate) fn can_revert(&self) -> bool {
        !self.is_busy() && self.has_draft()
    }

    pub(crate) fn has_draft(&self) -> bool {
        !self.edits.is_empty() || self.paddle_drafts.iter().flatten().any(Option::is_some)
    }

    #[cfg(any(debug_assertions, test))]
    pub(crate) fn reread_demo(&mut self) {
        if self.is_demo() {
            self.write_unverified = None;
            self.snapshot_current = true;
            self.preview = None;
            self.confirming = false;
            self.status = Status::ReadComplete;
        }
    }

    #[cfg(any(debug_assertions, test))]
    pub(crate) fn save_demo(&mut self, interrupt: bool) {
        if !self.is_demo() || !self.is_confirming() || !self.can_write() {
            return;
        }
        if interrupt {
            self.require_refresh("Simulated USB interruption.".into());
            return;
        }
        let Some(request) = self.request() else {
            return;
        };
        match plan(&request).and_then(|result| elite_profiles::describe(result.expected, None)) {
            Ok(read) => {
                self.clear_draft();
                self.read = Some(LoadedProfiles {
                    read,
                    device_id: String::new(),
                });
                self.status = Status::DemoSaved;
            }
            Err(error) => {
                self.confirming = false;
                self.status = Status::Failed(format!("{error:#}"));
            }
        }
    }

    pub(crate) fn set_usb(&mut self, usb: UsbConnection) -> bool {
        if self.is_demo() {
            return false;
        }
        if self.usb != usb {
            let count = usb_count(usb.devices);
            if count != usb_count(self.usb.devices) {
                event("gui.usb_count", "changed", Duration::ZERO, count);
            }
            let identity = self
                .read
                .as_ref()
                .and_then(|bound| usb.matches_helper(&bound.device_id));
            let settling = self
                .reattach_until
                .is_some_and(|until| Instant::now() <= until);
            self.snapshot_current = settling && identity == Some(true);
            if identity == Some(false) || usb.devices == Devices::Multiple {
                self.reattach_until = None;
            }
            self.confirming = false;
            self.usb = usb;
            return true;
        }
        false
    }

    pub(crate) fn usb_present(&self) -> bool {
        matches!(self.usb.devices, Devices::One(_))
    }

    pub(crate) fn devices(&self) -> Devices {
        self.usb.devices
    }

    pub(crate) fn needs_read(&self) -> bool {
        self.read.is_some() && !self.snapshot_current
    }

    pub(crate) fn invalidate_usb_snapshot(&mut self) {
        self.snapshot_current = false;
        self.confirming = false;
        self.reattach_until = None;
    }

    // libusb may release the captured device just before IOKit publishes its new entry.
    // Only an identified return of the controller read by the helper can complete that transition.
    fn bind_after_job(&mut self) {
        self.snapshot_current = self
            .read
            .as_ref()
            .is_some_and(|bound| self.usb.matches_helper(&bound.device_id) == Some(true));
        self.reattach_until = Some(Instant::now() + Duration::from_secs(5));
    }

    pub(crate) fn slot(&self) -> u8 {
        self.slot
    }

    pub(crate) fn layout(&self) -> Layout {
        self.layout
    }

    pub(crate) fn snapshot(&self) -> Option<&ReadResult> {
        self.read.as_ref().map(|bound| &bound.read)
    }

    pub(crate) fn preview(&self) -> Option<&Preview> {
        self.preview.as_ref()
    }

    pub(crate) fn status(&self) -> &Status {
        &self.status
    }

    pub(crate) fn is_busy(&self) -> bool {
        matches!(self.status, Status::Working(_))
    }

    pub(crate) fn is_confirming(&self) -> bool {
        self.confirming
    }

    pub(crate) fn select_slot(&mut self, slot: u8) -> bool {
        if self.is_busy() || !(1..=3).contains(&slot) {
            return false;
        }
        self.slot = slot;
        self.set_layout(Layout::Standard)
    }

    pub(crate) fn set_layout(&mut self, layout: Layout) -> bool {
        if self.is_busy() {
            return false;
        }
        self.layout = layout;
        self.confirming = false;
        true
    }

    pub(crate) fn is_editable_layout(&self) -> bool {
        self.slot == WRITABLE_SLOT && self.layout == Layout::Standard
    }

    pub(crate) fn assignments(&self) -> &[Assignment] {
        self.snapshot()
            .and_then(|read| read.slots.iter().find(|slot| slot.slot == self.slot))
            .map(|slot| match self.layout {
                Layout::Standard => slot.assignments.as_slice(),
                Layout::Shift => slot.shift_assignments.as_slice(),
            })
            .unwrap_or_default()
    }

    pub(crate) fn setting<'a>(&'a self, assignment: &'a Assignment) -> &'a Output {
        if self.is_editable_layout()
            && let Some(draft) = self.edits.get(&assignment.input)
            && let Some(option) = assignment
                .options
                .iter()
                .find(|option| option.value == *draft)
        {
            return option;
        }
        &assignment.current
    }

    pub(crate) fn options<'a>(
        &self,
        assignment: &'a Assignment,
    ) -> impl Iterator<Item = &'a Output> + use<'a> {
        let editable = self.is_editable_layout();
        let prefix = if PADDLES.contains(&assignment.input.as_str())
            && self
                .setting(assignment)
                .value
                .starts_with(PaddleMode::Keyboard.prefix())
        {
            PaddleMode::Keyboard.prefix()
        } else {
            PaddleMode::Gamepad.prefix()
        };
        assignment
            .options
            .iter()
            .filter(move |option| editable && option.value.starts_with(prefix))
    }

    pub(crate) fn edit(&mut self, input: &str, value: &str) -> bool {
        if self.is_busy() {
            return false;
        }
        let Some(assignment) = self.assignments().iter().find(|item| item.input == input) else {
            return false;
        };
        if !self.options(assignment).any(|option| option.value == value) {
            return false;
        }
        let changed = value != assignment.current.value;
        self.set_edit(input, value, changed);
        true
    }

    pub(crate) fn supports_paddle_keyboard(&self) -> bool {
        self.is_editable_layout()
            && PADDLES.iter().all(|input| {
                self.assignments().iter().any(|item| {
                    item.input == *input
                        && item
                            .options
                            .iter()
                            .any(|option| option.value.starts_with(PaddleMode::Keyboard.prefix()))
                })
            })
    }

    pub(crate) fn paddle_mode(&self) -> PaddleMode {
        let keyboard = self.assignments().iter().any(|item| {
            item.input == PADDLES[0]
                && self
                    .setting(item)
                    .value
                    .starts_with(PaddleMode::Keyboard.prefix())
        });
        if keyboard {
            PaddleMode::Keyboard
        } else {
            PaddleMode::Gamepad
        }
    }

    pub(crate) fn is_paddle_override(&self, assignment: &Assignment) -> bool {
        let Some(index) = PADDLES.iter().position(|&input| input == assignment.input) else {
            return false;
        };
        let saved = &assignment.current.value;
        let draft = &self.setting(assignment).value;
        if draft == saved {
            return false;
        }
        let mode = if draft.starts_with(PaddleMode::Keyboard.prefix()) {
            PaddleMode::Keyboard
        } else {
            PaddleMode::Gamepad
        };
        draft != &mode.fallback_output(index, saved)
    }

    pub(crate) fn set_paddle_mode(&mut self, mode: PaddleMode) -> bool {
        let previous_mode = self.paddle_mode();
        if self.is_busy() || !self.supports_paddle_keyboard() || mode == previous_mode {
            return false;
        }
        let mut outputs = Vec::with_capacity(PADDLES.len());
        let mut previous = std::array::from_fn(|_| None);
        for (index, input) in PADDLES.into_iter().enumerate() {
            let Some(assignment) = self.assignments().iter().find(|item| item.input == input)
            else {
                return false;
            };
            let original = &assignment.current.value;
            let current = &self.setting(assignment).value;
            if *current != previous_mode.fallback_output(index, original) {
                previous[index] = Some(current.clone());
            }
            let remembered = self.paddle_drafts[mode.index()][index]
                .as_ref()
                .filter(|value| {
                    assignment
                        .options
                        .iter()
                        .any(|option| option.value.as_str() == value.as_str())
                });
            let value = remembered
                .cloned()
                .unwrap_or_else(|| mode.fallback_output(index, original));
            if !assignment
                .options
                .iter()
                .any(|option| option.value == value)
            {
                return false;
            }
            let changed = value != *original;
            outputs.push((input, value, changed));
        }
        // The selected mode's changes live in edits. Keep only overrides for the other mode.
        self.paddle_drafts[mode.index()] = Default::default();
        self.paddle_drafts[previous_mode.index()] = previous;
        for (input, value, changed) in outputs {
            self.set_edit(input, &value, changed);
        }
        true
    }

    fn set_edit(&mut self, input: &str, value: &str, changed: bool) {
        if changed {
            self.edits.insert(input.to_owned(), value.to_owned());
        } else {
            self.edits.remove(input);
        }
        self.preview = None;
        self.confirming = false;
        self.status = Status::DraftChanged;
    }

    pub(crate) fn reset_draft(&mut self) -> bool {
        if !self.can_revert() {
            return false;
        }
        self.clear_draft();
        self.status = Status::DraftReset;
        true
    }

    pub(crate) fn can_read(&self) -> bool {
        self.usb_present() && !self.is_busy()
    }

    pub(crate) fn can_preview(&self) -> bool {
        self.is_editable_layout() && !self.is_busy() && !self.edits.is_empty()
    }

    pub(crate) fn can_write(&self) -> bool {
        self.can_preview()
            && (self.is_demo() || self.usb_present())
            && self.snapshot_current
            && self
                .preview
                .as_ref()
                .is_some_and(|plan| !plan.changes.is_empty())
    }

    pub(crate) fn start_read(&mut self) -> Option<Job> {
        if !self.can_read() {
            return None;
        }
        self.confirming = false;
        self.status = Status::Working(Operation::Read);
        Some(Job(Work::Read))
    }

    pub(crate) fn preview_draft(&mut self) -> bool {
        if !self.can_preview() {
            return false;
        }
        let Some(request) = self.request() else {
            return false;
        };
        self.confirming = false;
        self.preview = None;
        self.status = match timed("gui.preview", request.edits.len(), || plan(&request)) {
            Ok(plan) => {
                self.preview = Some(plan.preview);
                Status::PreviewReady
            }
            Err(error) => Status::Failed(format!("{error:#}")),
        };
        true
    }

    pub(crate) fn confirm_write(&mut self) -> bool {
        if !self.can_write() {
            return false;
        }
        self.reattach_until = None;
        self.confirming = true;
        event(
            "gui.write_confirmation",
            "shown",
            Duration::ZERO,
            self.edits.len(),
        );
        true
    }

    pub(crate) fn cancel_confirmation(&mut self) {
        if self.confirming {
            event(
                "gui.write_confirmation",
                "cancelled",
                Duration::ZERO,
                self.edits.len(),
            );
        }
        self.confirming = false;
    }

    pub(crate) fn start_write(&mut self) -> Option<Job> {
        if self.is_demo() || !self.confirming || !self.can_write() {
            return None;
        }
        let request = self.request()?;
        self.confirming = false;
        self.status = Status::Working(Operation::Write);
        Some(Job(Work::Write(
            request,
            self.read.as_ref()?.device_id.clone(),
        )))
    }

    pub(crate) fn complete(&mut self, completion: Completion) {
        self.status = match (&self.status, completion.0) {
            (Status::Working(Operation::Read), Outcome::Read(result)) => match result {
                Ok(bound) => self.accept_read(bound),
                Err(error) => Status::Failed(format!("{error:#}")),
            },
            (Status::Working(Operation::Write), Outcome::Write(result)) => match result {
                Ok(outcome) => {
                    self.clear_draft();
                    self.read = Some(outcome.profiles);
                    self.bind_after_job();
                    Status::WriteVerified(outcome.backup)
                }
                Err(WriteError::BeforeWrite(error)) => Status::Failed(format!("{error:#}")),
                Err(WriteError::RefreshRequired(error)) => {
                    self.require_refresh(format!("{error:#}"));
                    return;
                }
            },
            _ => return,
        };
    }

    fn require_refresh(&mut self, message: String) {
        self.preview = None;
        self.confirming = false;
        self.snapshot_current = false;
        self.reattach_until = None;
        self.write_unverified = Some(message.clone());
        self.status = Status::Failed(message);
    }

    fn accept_read(&mut self, bound: LoadedProfiles) -> Status {
        let same_device = self
            .read
            .as_ref()
            .is_some_and(|old| old.device_id == bound.device_id);
        let was_dirty = self.has_draft();
        if let Some(slot) = bound.read.slots.iter().find(|s| s.slot == WRITABLE_SLOT) {
            for item in &slot.assignments {
                if self.edits.get(&item.input) == Some(&item.current.value) {
                    self.edits.remove(&item.input);
                }
            }
        }
        self.read = Some(bound);
        // A draft always targets standard slot 3, even while another tab is visible.
        // Keep outstanding edits together only if the same planner can still apply them.
        let discard = was_dirty
            && (!same_device
                || (!self.edits.is_empty()
                    && !self.request().is_some_and(|request| plan(&request).is_ok())));
        let dropped = if discard {
            self.clear_draft();
            true
        } else if was_dirty {
            self.reconcile_paddle_drafts()
        } else {
            false
        };
        self.write_unverified = None;
        self.preview = None;
        self.confirming = false;
        self.bind_after_job();
        if dropped {
            Status::ReadReplacedDraft
        } else {
            Status::ReadComplete
        }
    }

    fn reconcile_paddle_drafts(&mut self) -> bool {
        let Some(slot) = self.read.as_ref().and_then(|bound| {
            bound
                .read
                .slots
                .iter()
                .find(|slot| slot.slot == WRITABLE_SLOT)
        }) else {
            return false;
        };
        let active_mode = if slot.assignments.iter().any(|item| {
            item.input == PADDLES[0]
                && self
                    .edits
                    .get(&item.input)
                    .unwrap_or(&item.current.value)
                    .starts_with(PaddleMode::Keyboard.prefix())
        }) {
            PaddleMode::Keyboard
        } else {
            PaddleMode::Gamepad
        };
        let mut dropped = false;
        for mode in [PaddleMode::Gamepad, PaddleMode::Keyboard] {
            for (index, input) in PADDLES.into_iter().enumerate() {
                let pending = &mut self.paddle_drafts[mode.index()][index];
                let Some(value) = pending.take() else {
                    continue;
                };
                let Some(item) = slot.assignments.iter().find(|item| {
                    item.input == input && item.options.iter().any(|option| option.value == value)
                }) else {
                    dropped = true;
                    continue;
                };
                if value == mode.fallback_output(index, &item.current.value) {
                    continue;
                }
                if mode == active_mode {
                    // A reread can bring the previously inactive mode into view.
                    self.edits.entry(item.input.clone()).or_insert(value);
                } else {
                    *pending = Some(value);
                }
            }
        }
        dropped
    }

    pub(crate) fn removes_last_keyboard_reference(&self) -> bool {
        let Some(read) = self.snapshot() else {
            return false;
        };
        let has_keys = |items: &[Assignment]| {
            PADDLES.iter().all(|paddle| {
                items
                    .iter()
                    .any(|item| item.input == *paddle && item.current.value.starts_with("key:"))
            })
        };
        let Some(preview) = &self.preview else {
            return false;
        };
        read.slots
            .iter()
            .any(|slot| slot.slot == WRITABLE_SLOT && has_keys(&slot.assignments))
            && !read
                .slots
                .iter()
                .any(|slot| slot.slot != WRITABLE_SLOT && has_keys(&slot.assignments))
            && preview.changes.iter().any(|change| {
                PADDLES.contains(&change.input.as_str()) && change.after.value.starts_with("pad:")
            })
    }

    fn request(&self) -> Option<EditRequest> {
        Some(EditRequest {
            slot: WRITABLE_SLOT,
            snapshot: self.snapshot()?.snapshot.clone(),
            edits: self
                .edits
                .iter()
                .map(|(input, output)| Edit {
                    input: input.clone(),
                    output: output.clone(),
                })
                .collect(),
        })
    }

    fn clear_draft(&mut self) {
        self.edits.clear();
        self.paddle_drafts = Default::default();
        self.preview = None;
        self.confirming = false;
    }

    pub(crate) fn saved_paddles(&self) -> impl Iterator<Item = (&Assignment, Option<&Output>)> {
        self.snapshot()
            .and_then(|read| read.slots.iter().find(|slot| slot.slot == self.slot))
            .into_iter()
            .flat_map(|slot| match self.layout {
                Layout::Standard => &slot.assignments,
                Layout::Shift => &slot.shift_assignments,
            })
            .filter(|item| PADDLES.contains(&item.input.as_str()))
            .map(|item| {
                let pending = self.setting(item);
                (item, (pending != &item.current).then_some(pending))
            })
    }
}

#[cfg(any(debug_assertions, test))]
fn demo_profile() -> ReadResult {
    use elite_profiles::{Page, Profile, describe, page_order, page_size};

    let snapshot = (1..=3)
        .map(|slot| Profile {
            slot,
            pages: page_order(slot)
                .into_iter()
                .enumerate()
                .map(|(index, id)| {
                    let mut bytes = vec![0; page_size(id)];
                    bytes[0] = 0x10;
                    if index <= 1 {
                        bytes[1..5].copy_from_slice(&[5, 7, 4, 6]);
                        bytes[5..17].copy_from_slice(&[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
                        if index == 0 && slot != 2 {
                            let keys = if slot == 1 { [10, 11, 9, 8] } else { TEST_KEYS };
                            bytes[1..5].copy_from_slice(&keys.map(|key| key + 0x39));
                            bytes[53..55].copy_from_slice(&[0xc0, 0x03]);
                        }
                    }
                    Page {
                        page_id: format!("{id:02x}"),
                        hex: hex::encode(bytes),
                    }
                })
                .collect(),
        })
        .collect();
    describe(snapshot, None).expect("valid synthetic Elite profile")
}

#[cfg(test)]
mod tests {
    use super::*;
    use elite_profiles::{Snapshot, describe};

    fn snapshot_fixture() -> Snapshot {
        serde_json::from_str(include_str!("../helper/testdata/profiles-before.json")).unwrap()
    }

    fn read_fixture() -> ReadResult {
        describe(snapshot_fixture(), Some(3)).unwrap()
    }

    fn read_editor() -> ProfileEditor {
        let mut editor = ProfileEditor::new(UsbConnection::default());
        assert!(editor.start_read().is_none());
        editor.set_usb(UsbConnection::fixture(1, "serial-01"));
        assert!(matches!(editor.start_read(), Some(Job(Work::Read))));
        editor.complete(Completion(Outcome::Read(Ok(LoadedProfiles {
            read: read_fixture(),
            device_id: "serial-01".into(),
        }))));
        editor
    }

    fn preview(editor: &mut ProfileEditor) -> EditRequest {
        let request = editor.request().unwrap();
        assert!(editor.preview_draft());
        assert!(matches!(editor.status(), Status::PreviewReady));
        assert_eq!(editor.preview(), Some(&plan(&request).unwrap().preview));
        request
    }

    #[test]
    fn requires_confirmed_preview_and_current_usb_before_issuing_one_write() {
        let mut editor = read_editor();
        assert!(editor.edit("P1", "pad:4"));
        assert!(editor.start_write().is_none());
        let previewed = preview(&mut editor);
        assert!(editor.start_write().is_none());
        assert!(editor.confirm_write());
        let Some(Job(Work::Write(applied, id))) = editor.start_write() else {
            panic!("expected a write job");
        };
        assert_eq!(id, "serial-01");
        assert_eq!(applied, previewed);
        assert_eq!(applied.slot, 3);
        assert_eq!(applied.snapshot, read_fixture().snapshot);
        assert_eq!(
            applied.edits,
            vec![Edit {
                input: "P1".into(),
                output: "pad:4".into()
            }]
        );
        assert!(editor.start_read().is_none());
        assert!(!editor.preview_draft());
        assert!(editor.start_write().is_none());
        assert!(!editor.select_slot(1));
        assert!(!editor.edit("P1", "pad:6"));
        editor.complete(Completion(Outcome::Write(Err(
            WriteError::RefreshRequired(anyhow::anyhow!("disconnected")),
        ))));
        assert!(matches!(editor.status(), Status::Failed(_)));
        assert!(editor.needs_read());
        assert!(editor.preview().is_none());
        assert!(editor.start_write().is_none());
    }

    #[test]
    fn cancelled_operations_preserve_draft_and_require_new_confirmation() {
        let mut editor = read_editor();
        assert!(editor.edit("P1", "pad:4"));
        let original = preview(&mut editor);
        assert!(editor.start_read().is_some());
        editor.complete(Completion(Outcome::Read(Err(anyhow::anyhow!("cancelled")))));
        assert_eq!(editor.request(), Some(original.clone()));
        assert!(editor.confirm_write());
        let job = editor.start_write().unwrap();
        editor.complete(job.rejected(anyhow::anyhow!("backup refused")));
        assert_eq!(editor.request(), Some(original));
        assert!(editor.can_write());
        assert!(!editor.is_confirming());
    }

    #[test]
    fn reconnect_invalidates_confirmation_even_for_equal_snapshot_bytes() {
        let mut editor = read_editor();
        assert!(editor.edit("P1", "pad:4"));
        preview(&mut editor);
        assert!(editor.confirm_write());
        editor.set_usb(UsbConnection::default());
        editor.set_usb(UsbConnection::fixture(2, "serial-02"));
        assert!(editor.needs_read());
        assert!(!editor.can_write());
        assert!(!editor.is_confirming());
        assert!(editor.preview_draft());
        assert!(!editor.confirm_write());
        assert!(editor.start_read().is_some());
        editor.complete(Completion(Outcome::Read(Ok(LoadedProfiles {
            read: read_fixture(),
            device_id: "serial-02".into(),
        }))));
        assert!(!editor.needs_read());
        assert!(!editor.can_preview()); // do not transfer A's edits to B
    }

    #[test]
    fn read_completion_only_binds_a_reappearing_controller_with_matching_identity() {
        for (id, current) in [("serial-01", true), ("serial-02", false)] {
            let mut editor = read_editor();
            assert!(editor.start_read().is_some());
            editor.set_usb(UsbConnection::default());
            editor.complete(Completion(Outcome::Read(Ok(LoadedProfiles {
                read: read_fixture(),
                device_id: "serial-01".into(),
            }))));
            editor.set_usb(UsbConnection::fixture(2, id));
            assert_eq!(!editor.needs_read(), current);
        }
    }

    #[test]
    fn return_may_publish_usb_entry_before_its_serial() {
        let mut editor = read_editor();
        editor.set_usb(UsbConnection::default());
        editor.set_usb(UsbConnection::fixture(2, ""));
        assert!(editor.needs_read());
        editor.set_usb(UsbConnection::fixture(2, "serial-01"));
        assert!(!editor.needs_read());
        // A subsequent confirmed write cannot outlive any unplug, even inside the settling window.
        assert!(editor.edit("P1", "pad:4"));
        preview(&mut editor);
        assert!(editor.confirm_write());
        editor.set_usb(UsbConnection::default());
        editor.set_usb(UsbConnection::fixture(3, "serial-01"));
        assert!(editor.needs_read());
        assert!(!editor.is_confirming());
    }

    #[test]
    fn reread_rejects_rebase_that_would_create_mixed_paddle_modes() {
        let mut editor = read_editor();
        let mut snapshot = snapshot_fixture();
        snapshot[2].pages[0].hex = snapshot[0].pages[0].hex.clone();
        editor.read.as_mut().unwrap().read = describe(snapshot, Some(3)).unwrap();
        assert!(editor.edit("P1", "key:11"));
        assert!(editor.start_read().is_some());
        editor.complete(Completion(Outcome::Read(Ok(LoadedProfiles {
            read: read_fixture(),
            device_id: "serial-01".into(),
        }))));
        assert!(!editor.can_preview());
        assert!(matches!(editor.status(), Status::ReadReplacedDraft));
    }

    #[test]
    fn partial_write_requires_fresh_read_and_repreview_before_retry() {
        let mut editor = read_editor();
        assert!(editor.edit("P1", "pad:4"));
        preview(&mut editor);
        assert!(editor.confirm_write());
        let _ = editor.start_write().unwrap();
        editor.complete(Completion(Outcome::Write(Err(
            WriteError::RefreshRequired(anyhow::anyhow!("partial")),
        ))));
        assert!(editor.needs_read());
        assert!(!editor.can_write());
        assert!(editor.start_read().is_some());
        editor.complete(Completion(Outcome::Read(Err(anyhow::anyhow!(
            "read failed"
        )))));
        assert_eq!(editor.write_unverified(), Some("partial"));
        assert!(matches!(editor.status(), Status::Failed(error) if error == "read failed"));
        assert!(editor.needs_read());
        let _ = editor.start_read().unwrap();
        editor.complete(Completion(Outcome::Read(Ok(LoadedProfiles {
            read: read_fixture(),
            device_id: "serial-01".into(),
        }))));
        assert!(editor.can_preview());
        assert!(!editor.can_write());
        assert!(editor.write_unverified().is_none());
    }

    #[test]
    fn warning_requires_losing_the_last_standard_keyboard_layout() {
        for another_reference in [false, true] {
            let mut snapshot = snapshot_fixture();
            let keyboard = snapshot[0].pages[0].hex.clone();
            if !another_reference {
                snapshot[0].pages[0].hex = snapshot[2].pages[0].hex.clone();
            }
            snapshot[2].pages[0].hex = keyboard;
            let mut editor = read_editor();
            editor.read.as_mut().unwrap().read = describe(snapshot, Some(3)).unwrap();
            assert!(editor.edit("A", "pad:5"));
            preview(&mut editor);
            assert!(!editor.removes_last_keyboard_reference());
            assert!(editor.set_paddle_mode(PaddleMode::Gamepad));
            preview(&mut editor);
            assert_eq!(editor.removes_last_keyboard_reference(), !another_reference);
        }
    }

    #[test]
    fn protects_slots_one_and_two_and_all_shift_layouts() {
        let mut editor = read_editor();
        for (slot, layout) in [
            (1, Layout::Standard),
            (2, Layout::Standard),
            (3, Layout::Shift),
        ] {
            assert!(editor.select_slot(slot));
            assert!(editor.set_layout(layout));
            assert!(!editor.assignments().is_empty());
            assert!(!editor.edit("P1", "pad:4"));
            assert!(!editor.set_paddle_mode(PaddleMode::Keyboard));
            assert!(!editor.confirm_write());
            assert!(!editor.preview_draft());
            assert!(editor.start_write().is_none());
        }
        assert!(!editor.select_slot(4));
    }

    #[test]
    fn changing_selection_or_draft_invalidates_confirmation() {
        let mut editor = read_editor();
        assert!(editor.edit("P1", "pad:4"));
        preview(&mut editor);
        assert!(editor.confirm_write());
        assert!(editor.select_slot(1));
        assert!(editor.select_slot(3));
        assert!(!editor.is_confirming());
        assert!(editor.start_write().is_none());
        assert!(editor.confirm_write());
        assert!(editor.set_layout(Layout::Shift));
        assert!(editor.set_layout(Layout::Standard));
        assert!(editor.start_write().is_none());
        assert!(editor.confirm_write());
        assert!(editor.edit("P1", "pad:6"));
        assert!(editor.preview().is_none());
        assert!(!editor.is_confirming());
        assert!(editor.start_write().is_none());
        assert!(editor.edit("P1", "pad:5"));
        assert!(!editor.preview_draft());
        assert!(!editor.can_write());
        assert!(!editor.confirm_write());
    }

    #[test]
    fn failed_repreview_cannot_reuse_an_older_result() {
        let mut editor = read_editor();
        assert!(editor.edit("P1", "pad:4"));
        preview(&mut editor);
        assert!(editor.can_write());
        editor.read.as_mut().unwrap().read.snapshot[2].pages[0]
            .hex
            .clear();
        assert!(editor.preview_draft());
        assert!(matches!(editor.status(), Status::Failed(_)));
        assert!(editor.preview().is_none());
        assert!(editor.can_preview());
        assert!(!editor.confirm_write());
    }

    #[test]
    fn changes_paddle_modes_as_a_group_without_changing_the_readback() {
        let mut editor = read_editor();
        assert!(!editor.edit("P1", "key:9"));
        assert!(editor.set_paddle_mode(PaddleMode::Keyboard));
        assert!(editor.paddle_mode() == PaddleMode::Keyboard);
        let labels: Vec<_> = editor
            .assignments()
            .iter()
            .take(PADDLES.len())
            .map(|item| editor.setting(item).value.as_str())
            .collect();
        assert_eq!(labels, ["key:9", "key:10", "key:8", "key:12"]);
        assert!(
            editor
                .assignments()
                .iter()
                .all(|item| !editor.is_paddle_override(item))
        );
        assert!(!editor.edit("P2", "pad:7"));
        assert!(editor.edit("P2", "key:8"));
        assert_eq!(editor.saved_paddles().nth(1).unwrap().0.current.label, "Y");
        assert!(editor.is_paddle_override(editor.saved_paddles().nth(1).unwrap().0));
        assert!(editor.set_paddle_mode(PaddleMode::Gamepad));
        assert!(!editor.can_preview());
        assert!(!editor.is_paddle_override(editor.saved_paddles().nth(1).unwrap().0));
        assert_eq!(editor.snapshot(), Some(&read_fixture()));
        assert!(editor.set_paddle_mode(PaddleMode::Keyboard));
        assert_eq!(
            editor.saved_paddles().nth(1).unwrap().1.unwrap().value,
            "key:8"
        );
        assert!(editor.is_paddle_override(editor.saved_paddles().nth(1).unwrap().0));
    }

    #[test]
    fn reread_preserves_only_the_overrides_in_a_dormant_paddle_mode() {
        let mut editor = read_editor();
        assert!(editor.start_read().is_some());
        editor.complete(Completion(Outcome::Read(Ok(LoadedProfiles {
            read: demo_profile(),
            device_id: "serial-01".into(),
        }))));
        assert!(editor.edit("P1", "key:7"));
        assert!(editor.set_paddle_mode(PaddleMode::Gamepad));

        // Another process changes P2 while the user views the Gamepad draft.
        let external_edit = EditRequest {
            slot: WRITABLE_SLOT,
            snapshot: demo_profile().snapshot,
            edits: vec![Edit {
                input: "P2".into(),
                output: "key:11".into(),
            }],
        };
        let updated_profiles = describe(plan(&external_edit).unwrap().expected, None).unwrap();
        assert!(editor.start_read().is_some());
        editor.complete(Completion(Outcome::Read(Ok(LoadedProfiles {
            read: updated_profiles,
            device_id: "serial-01".into(),
        }))));

        assert!(editor.set_paddle_mode(PaddleMode::Keyboard));
        let mut paddles = editor.saved_paddles();
        assert_eq!(paddles.next().unwrap().1.unwrap().value, "key:7");
        let (saved, pending) = paddles.next().unwrap();
        assert_eq!(saved.current.value, "key:11");
        assert!(pending.is_none());
        assert_eq!(editor.change_count(), 1);
    }

    #[test]
    fn reread_can_activate_a_dormant_paddle_override() {
        let mut editor = read_editor();
        assert!(editor.set_paddle_mode(PaddleMode::Keyboard));
        assert!(editor.set_paddle_mode(PaddleMode::Gamepad));
        assert!(!editor.has_draft());
        assert!(editor.set_paddle_mode(PaddleMode::Keyboard));
        assert!(editor.edit("P2", "key:8"));
        assert!(editor.set_paddle_mode(PaddleMode::Gamepad));
        assert_eq!(editor.change_count(), 0);
        assert!(editor.has_draft());

        assert!(editor.select_slot(1));
        assert!(editor.start_read().is_some());
        editor.complete(Completion(Outcome::Read(Ok(LoadedProfiles {
            read: demo_profile(),
            device_id: "serial-01".into(),
        }))));
        assert!(editor.select_slot(3));
        let (saved, pending) = editor.saved_paddles().nth(1).unwrap();
        assert_eq!(saved.current.value, "key:10");
        assert_eq!(pending.unwrap().value, "key:8");
        assert_eq!(editor.change_count(), 1);
    }

    #[test]
    fn demo_recovery_keeps_the_draft_without_creating_usb_jobs() {
        let mut editor = ProfileEditor::demo();
        editor.set_usb(UsbConnection::fixture(1, "serial-01"));
        assert!(editor.start_read().is_none());
        assert!(editor.edit("P1", "key:7"));
        assert!(editor.select_slot(1));
        assert_eq!(editor.change_count(), 1);
        assert!(!editor.can_preview());
        assert!(editor.select_slot(3));
        assert!(editor.preview_draft());
        assert!(editor.confirm_write());
        assert!(editor.start_write().is_none());
        editor.save_demo(true);
        assert!(editor.needs_read());
        assert!(editor.write_unverified().is_some());
        assert!(!editor.can_write());
        assert_eq!(editor.saved_paddles().next().unwrap().0.current.label, "F9");
        editor.reread_demo();
        assert_eq!(
            editor.saved_paddles().next().unwrap().1.unwrap().label,
            "F7"
        );
        assert!(editor.preview_draft());
        assert!(editor.confirm_write());
        editor.save_demo(false);
        assert!(matches!(editor.status(), Status::DemoSaved));
        assert_eq!(editor.saved_paddles().next().unwrap().0.current.label, "F7");
        assert_eq!(editor.change_count(), 0);
    }
}
