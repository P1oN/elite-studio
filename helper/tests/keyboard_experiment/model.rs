//! Offline experiment model. This module is compiled only by the integration
//! test, and the executor accepts only the simulated controller below.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use elite_profiles::{
    Edit, EditRequest, Plan, Snapshot, SupportLevel, WRITABLE_SLOT, decode_snapshot, page_order,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

#[path = "authority.rs"]
mod authority;
use authority::Authority;

pub(super) type PermitId = u64;
type SnapshotHash = [u8; 32];

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub(super) struct Identity {
    pub model: String,
    pub serial: String,
    pub firmware: String,
}

#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
enum Action {
    Bootstrap { edits: Vec<Edit> },
    Restore { attempt: PermitId },
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
struct Permit {
    epoch: u64,
    device: Identity,
    generation: u64,
    expires_at: u64,
    slot: u8,
    action: Action,
    source: SnapshotHash,
    committed_source: SnapshotHash,
    expected: SnapshotHash,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum PermitSyncStep {
    File,
    Directory,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ConsumptionFault {
    UsedDirectorySync,
    BeforeTransition,
    BeforeCheckpoint,
    CheckpointDirectorySync,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct PermitUse {
    generation: u64,
    backup: Snapshot,
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct DeviceProgress {
    revision: u64,
    generation: u64,
    attempt: AttemptState,
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum AttemptState {
    #[default]
    Idle,
    NeedsRecovery(RecoveryProgress),
    Closed {
        attempt: PermitId,
    },
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct RecoveryProgress {
    attempt: PermitId,
    attempted_pages: BTreeSet<u8>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
struct PendingConsumption {
    permit_id: PermitId,
    used: PermitUse,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
enum UpdateKind {
    Consumption(PendingConsumption),
    Phase { canceled: DeviceProgress },
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
struct PendingUpdate {
    next: DeviceProgress,
    kind: UpdateKind,
}

impl PendingUpdate {
    fn matches(&self, progress: &DeviceProgress) -> bool {
        self.next == *progress
            || matches!(&self.kind, UpdateKind::Phase { canceled } if canceled == progress)
    }

    fn consumption(&self) -> Option<&PendingConsumption> {
        match &self.kind {
            UpdateKind::Consumption(consumption) => Some(consumption),
            UpdateKind::Phase { .. } => None,
        }
    }
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ControllerState {
    progress: DeviceProgress,
    pending: Option<PendingUpdate>,
}

struct RecoveryPlan {
    backup: Snapshot,
    bootstrap_expected: Snapshot,
}

enum WriteTarget<'a> {
    Bootstrap(&'a Snapshot),
    Restore {
        attempt: PermitId,
        plan: &'a RecoveryPlan,
    },
}

struct DeviceJournal<'a> {
    _lock: File,
    _registration: MutexGuard<'a, ()>,
    lock_path: &'a Path,
    authority: &'a Authority,
    path: PathBuf,
    uses: PathBuf,
    transitions: PathBuf,
    staging: PathBuf,
    state: ControllerState,
}

impl DeviceJournal<'_> {
    fn save_trusted(&mut self, next: ControllerState) -> Result<()> {
        self.authority.update(|authority| {
            let current = authority
                .controllers
                .get_mut(self.lock_path)
                .context("missing trusted controller state")?;
            ensure!(*current == self.state, "trusted controller head changed");
            *current = next.clone();
            Ok(())
        })?;
        self.state = next;
        Ok(())
    }

    fn confirm_progress(&mut self, progress: DeviceProgress) -> Result<()> {
        self.save_trusted(ControllerState {
            progress,
            pending: None,
        })
    }

    fn check_bootstrap_allowed(&self) -> Result<()> {
        ensure!(
            !matches!(self.state.progress.attempt, AttemptState::NeedsRecovery(_)),
            "another bootstrap attempt still requires recovery"
        );
        Ok(())
    }

    fn check_approval(&self, permit: &Permit) -> Result<()> {
        ensure!(
            permit.generation == self.state.progress.generation,
            "stale approval; issue a new permit for this controller"
        );
        Ok(())
    }

    fn consume(
        &mut self,
        id: PermitId,
        before: &Snapshot,
        fault: Option<ConsumptionFault>,
    ) -> Result<()> {
        ensure!(
            self.state.pending.is_none(),
            "previous journal update is unresolved"
        );
        let progress = &self.state.progress;
        let generation = progress
            .generation
            .checked_add(1)
            .context("experiment generation exhausted")?;
        let pending = PendingUpdate {
            next: DeviceProgress {
                generation,
                revision: progress
                    .revision
                    .checked_add(1)
                    .context("experiment journal revision exhausted")?,
                attempt: progress.attempt.clone(),
            },
            kind: UpdateKind::Consumption(PendingConsumption {
                permit_id: id,
                used: PermitUse {
                    generation,
                    backup: before.clone(),
                },
            }),
        };
        self.save_trusted(ControllerState {
            progress: progress.clone(),
            pending: Some(pending),
        })?;
        self.finish_consumption(fault)
    }

    fn finish_consumption(&mut self, fault: Option<ConsumptionFault>) -> Result<()> {
        let pending = self
            .state
            .pending
            .as_ref()
            .context("missing pending consumption")?;
        let consumption = pending
            .consumption()
            .context("pending journal update is not a consumption")?;
        // The reservation stays in the authority until all files are synced.
        // This path only updates the journal and cannot send Begin.
        sync_reserved_record(
            &self.staging,
            &self.uses.join(used_name(consumption.permit_id)),
            &consumption.used,
            None,
            fault == Some(ConsumptionFault::UsedDirectorySync),
        )?;
        ensure!(
            fault != Some(ConsumptionFault::BeforeTransition),
            "injected failure before consumption transition"
        );
        self.sync_transition(&pending.next, None)?;
        ensure!(
            fault != Some(ConsumptionFault::BeforeCheckpoint),
            "injected failure before consumption checkpoint"
        );
        Self::persist_checkpoint(
            &self.staging,
            &self.path,
            &pending.next,
            fault == Some(ConsumptionFault::CheckpointDirectorySync),
        )?;
        self.confirm_progress(pending.next.clone())
    }

    fn reconcile(&mut self) -> Result<()> {
        let Some(pending) = &self.state.pending else {
            return Ok(());
        };
        match &pending.kind {
            UpdateKind::Consumption(_) => self.finish_consumption(None),
            UpdateKind::Phase { canceled } => {
                // The operation returned before using this phase. Preserve the
                // last confirmed page scope at the reserved revision.
                self.sync_transition(canceled, Some(&pending.next))?;
                Self::persist_checkpoint(&self.staging, &self.path, canceled, false)?;
                self.confirm_progress(canceled.clone())
            }
        }
    }

    fn mark_page_write_intent(
        &mut self,
        attempt: PermitId,
        page: u8,
        fail_sync: bool,
    ) -> Result<()> {
        let mut recovery = match &self.state.progress.attempt {
            AttemptState::NeedsRecovery(previous) => {
                ensure!(
                    previous.attempt == attempt,
                    "another bootstrap attempt still requires recovery"
                );
                previous.clone()
            }
            _ => RecoveryProgress {
                attempt,
                attempted_pages: BTreeSet::new(),
            },
        };
        recovery.attempted_pages.insert(page);
        self.save_phase(AttemptState::NeedsRecovery(recovery), fail_sync)
    }

    fn close(&mut self, attempt: PermitId) -> Result<()> {
        self.recovery(attempt)?;
        self.save_phase(AttemptState::Closed { attempt }, false)
    }

    fn recovery(&self, attempt: PermitId) -> Result<&RecoveryProgress> {
        match &self.state.progress.attempt {
            AttemptState::NeedsRecovery(recovery)
                if recovery.attempt == attempt && !recovery.attempted_pages.is_empty() =>
            {
                Ok(recovery)
            }
            AttemptState::Closed { attempt: closed } if *closed == attempt => {
                bail!("bootstrap attempt already verified")
            }
            _ => bail!("no page write intent for this bootstrap attempt"),
        }
    }

    fn check_recovery_source(
        &self,
        attempt: PermitId,
        observed: &Snapshot,
        plan: &RecoveryPlan,
    ) -> Result<()> {
        verify_untouched_slots(observed, &plan.backup)?;
        let recovery = self.recovery(attempt)?;
        let index = usize::from(WRITABLE_SLOT - 1);
        for (((current, original), expected), id) in observed[index]
            .pages
            .iter()
            .zip(&plan.backup[index].pages)
            .zip(&plan.bootstrap_expected[index].pages)
            .zip(page_order(WRITABLE_SLOT))
        {
            if current == original {
                continue;
            }
            ensure!(
                recovery.attempted_pages.contains(&id),
                "page {id:02x} differs outside the bootstrap write intents"
            );
            for (offset, ((current, original), expected)) in hex::decode(&current.hex)?
                .into_iter()
                .zip(hex::decode(&original.hex)?)
                .zip(hex::decode(&expected.hex)?)
                .enumerate()
            {
                ensure!(
                    current == original || current == expected,
                    "page {id:02x} byte {offset} differs from both approved snapshots"
                );
            }
        }
        Ok(())
    }

    fn save_phase(&mut self, attempt: AttemptState, fail_sync: bool) -> Result<()> {
        ensure!(
            self.state.pending.is_none(),
            "previous journal update is unresolved"
        );
        let previous = &self.state.progress;
        let revision = previous
            .revision
            .checked_add(1)
            .context("experiment journal revision exhausted")?;
        let next = DeviceProgress {
            revision,
            generation: previous.generation,
            attempt,
        };
        let pending = PendingUpdate {
            next: next.clone(),
            kind: UpdateKind::Phase {
                canceled: DeviceProgress {
                    revision,
                    ..previous.clone()
                },
            },
        };
        self.save_trusted(ControllerState {
            progress: previous.clone(),
            pending: Some(pending),
        })?;
        self.sync_transition(&next, None)?;
        Self::persist_checkpoint(&self.staging, &self.path, &next, fail_sync)?;
        self.confirm_progress(next)
    }

    fn sync_transition(
        &self,
        progress: &DeviceProgress,
        replace: Option<&DeviceProgress>,
    ) -> Result<()> {
        sync_reserved_record(
            &self.staging,
            &self.transitions.join(transition_name(progress.revision)),
            progress,
            replace,
            false,
        )
    }

    fn persist_checkpoint(
        staging: &Path,
        path: &Path,
        progress: &DeviceProgress,
        fail_directory_sync: bool,
    ) -> Result<()> {
        let directory = path.parent().context("missing journal directory")?;
        stage_record(staging, progress)?.persist(path)?;
        ensure!(
            !fail_directory_sync,
            "injected journal checkpoint directory sync failure"
        );
        File::open(directory)?.sync_all()?;
        Ok(())
    }
}

fn stage_record(directory: &Path, value: &impl Serialize) -> Result<tempfile::NamedTempFile> {
    let mut staged =
        tempfile::NamedTempFile::new_in(directory).context("cannot stage journal record")?;
    serde_json::to_writer(staged.as_file_mut(), value)?;
    staged.as_file().sync_all()?;
    Ok(staged)
}

fn sync_reserved_record<T: DeserializeOwned + Eq + Serialize>(
    staging: &Path,
    path: &Path,
    expected: &T,
    replace: Option<&T>,
    fail_directory_sync: bool,
) -> Result<()> {
    let directory = path.parent().context("missing record directory")?;
    match File::open(path) {
        Ok(file) => {
            let record: T = serde_json::from_reader(&file).context("invalid reserved record")?;
            if record == *expected {
                file.sync_all()?;
            } else {
                ensure!(
                    replace == Some(&record),
                    "record differs from the trusted journal update"
                );
                stage_record(staging, expected)?.persist(path)?;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            stage_record(staging, expected)?.persist_noclobber(path)?;
        }
        Err(error) => return Err(error.into()),
    }
    ensure!(
        !fail_directory_sync,
        "injected consumption record directory sync failure"
    );
    File::open(directory)?.sync_all()?;
    Ok(())
}

fn used_name(id: PermitId) -> String {
    format!("{id:016x}.used.json")
}

fn transition_name(revision: u64) -> String {
    format!("{revision:016x}.json")
}

fn snapshot_hash(snapshot: &Snapshot) -> Result<SnapshotHash> {
    let pages = decode_snapshot(snapshot)?;
    let mut hash = Sha256::new();
    hash.update(b"Elite Studio offline profile snapshot v1\0");
    for id in (1..=3).flat_map(page_order) {
        let bytes = &pages[&id];
        hash.update([id, bytes.len() as u8]);
        hash.update(bytes);
    }
    Ok(hash.finalize().into())
}

fn bootstrap_plan(request: &EditRequest) -> Result<Plan> {
    let plan = elite_profiles::plan(request)?;
    ensure!(
        plan.preview.support == SupportLevel::ExperimentalBootstrap,
        "expected an experimental bootstrap plan"
    );
    Ok(plan)
}

fn bootstrap_action(request: &EditRequest) -> Action {
    let mut edits = request.edits.clone();
    edits.sort_by(|left, right| left.input.cmp(&right.input));
    Action::Bootstrap { edits }
}

fn verify_untouched_slots(before: &Snapshot, after: &Snapshot) -> Result<()> {
    // Both snapshots are canonical by the time this runs.
    let target = usize::from(WRITABLE_SLOT - 1);
    ensure!(before[..target] == after[..target], "another slot differs");
    Ok(())
}

struct RegisteredController {
    lock_path: PathBuf,
    registration: Mutex<()>,
    device: Arc<Mutex<MockDevice>>,
}

struct MockAuthority {
    controllers: Mutex<BTreeMap<PathBuf, Arc<RegisteredController>>>,
    trusted: Authority,
    permit_sync_failure: Mutex<Option<PermitSyncStep>>,
    consumption_fault: Mutex<Option<ConsumptionFault>>,
    intent_sync_failure: Mutex<Option<u8>>,
}

/// The simulator is independent of its host's permit store. Reopening the
/// store must not reset the controller, discard writes, or clear uncertainty.
#[derive(Clone, Default)]
pub(super) struct MockControllers {
    devices: Arc<Mutex<BTreeMap<PathBuf, Arc<Mutex<MockDevice>>>>>,
}

#[derive(Clone)]
pub(super) struct PermitStore {
    pub path: PathBuf,
    hardware: MockControllers,
    authority: Arc<MockAuthority>,
}

impl PermitStore {
    pub fn create(path: &Path, trusted: &Path, hardware: MockControllers) -> Result<Self> {
        let (path, trusted) = Self::separate_paths(path, trusted)?;
        let authority = Authority::create(&path, &trusted)?;
        Self::with_authority(path, hardware, authority)
    }

    pub fn open(path: &Path, trusted: &Path, hardware: MockControllers) -> Result<Self> {
        let (path, trusted) = Self::separate_paths(path, trusted)?;
        let authority = Authority::open(&path, &trusted)?;
        Self::with_authority(path, hardware, authority)
    }

    fn separate_paths(path: &Path, trusted: &Path) -> Result<(PathBuf, PathBuf)> {
        let path = path.canonicalize()?;
        let trusted = trusted.canonicalize()?;
        ensure!(
            !trusted.starts_with(&path) && !path.starts_with(&trusted),
            "mock journal and trusted authority must have separate roots"
        );
        Ok((path, trusted))
    }

    fn with_authority(
        path: PathBuf,
        hardware: MockControllers,
        trusted: Authority,
    ) -> Result<Self> {
        let controllers = {
            let devices = hardware
                .devices
                .lock()
                .map_err(|_| anyhow!("mock devices unavailable"))?;
            trusted.read(|state| {
                let mut controllers = BTreeMap::new();
                for lock_path in state.controllers.keys() {
                    if let Some(device) = devices.get(lock_path) {
                        controllers.insert(
                            lock_path.clone(),
                            Arc::new(RegisteredController {
                                lock_path: lock_path.clone(),
                                registration: Mutex::default(),
                                device: Arc::clone(device),
                            }),
                        );
                    }
                }
                Ok(controllers)
            })?
        };
        Ok(Self {
            path,
            hardware,
            authority: Arc::new(MockAuthority {
                controllers: Mutex::new(controllers),
                trusted,
                permit_sync_failure: Mutex::default(),
                consumption_fault: Mutex::default(),
                intent_sync_failure: Mutex::default(),
            }),
        })
    }

    pub fn connect(&self, device: &Identity) -> Result<MockTransport> {
        Ok(MockTransport(self.registered_controller(device)?))
    }

    pub fn register_device(&self, device: &Identity, snapshot: &Snapshot) -> Result<()> {
        decode_snapshot(snapshot)?;
        let (lock_path, path, uses) = self.device_paths(device)?;
        let transitions = path.with_extension("transitions");
        let staging = path.with_extension("staging");
        let mut controllers = self
            .authority
            .controllers
            .lock()
            .map_err(|_| anyhow!("mock controller registry unavailable"))?;
        let mut devices = self
            .hardware
            .devices
            .lock()
            .map_err(|_| anyhow!("mock devices unavailable"))?;
        let trusted = &self.authority.trusted;
        ensure!(
            !devices.contains_key(&lock_path)
                && trusted.read(|state| Ok(!state.controllers.contains_key(&lock_path)))?,
            "mock controller already registered with the authority"
        );
        ensure!(!path.try_exists()?, "controller journal already exists");
        ensure!(
            !uses.try_exists()?,
            "controller consumption history already exists"
        );
        ensure!(
            !transitions.try_exists()?,
            "controller transition history already exists"
        );
        ensure!(
            !staging.try_exists()?,
            "controller staging directory already exists"
        );
        // Registration is allowed only for a new controller. Surviving permits
        // forbid recreating generation zero even if the journal is lost.
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_string_lossy()
                .ends_with(".permit.json")
            {
                let permit: Permit = self.read_record(&entry.path())?;
                ensure!(
                    permit.device.model != device.model || permit.device.serial != device.serial,
                    "cannot register a controller with existing permits"
                );
            }
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)
            .context("cannot create controller lock")?;
        lock.lock()
            .context("cannot lock the mock controller journal")?;
        fs::DirBuilder::new().mode(0o700).create(uses)?;
        fs::DirBuilder::new().mode(0o700).create(&transitions)?;
        fs::DirBuilder::new().mode(0o700).create(&staging)?;
        let mock_device = Arc::new(Mutex::new(MockDevice {
            identity: device.clone(),
            snapshot: snapshot.clone(),
            committed_snapshot: snapshot.clone(),
            commands: Vec::new(),
            fault: None,
            readable: true,
            protocol_phase: ProtocolPhase::Idle,
            uncertain_control: None,
        }));
        let initial = ControllerState::default();
        sync_reserved_record(
            &staging,
            &transitions.join(transition_name(initial.progress.revision)),
            &initial.progress,
            None,
            false,
        )?;
        DeviceJournal::persist_checkpoint(&staging, &path, &initial.progress, false)?;
        trusted.update(|state| {
            state.controllers.insert(lock_path.clone(), initial);
            Ok(())
        })?;
        devices.insert(lock_path.clone(), Arc::clone(&mock_device));
        controllers.insert(
            lock_path.clone(),
            Arc::new(RegisteredController {
                lock_path,
                registration: Mutex::default(),
                device: mock_device,
            }),
        );
        Ok(())
    }

    pub fn approve_bootstrap(
        &self,
        id: PermitId,
        device: Identity,
        request: &EditRequest,
        expected: &Snapshot,
        expires_at: u64,
    ) -> Result<()> {
        ensure!(
            [&device.model, &device.serial, &device.firmware]
                .iter()
                .all(|value| !value.trim().is_empty()),
            "model, serial and firmware are required"
        );
        let expected_hash = snapshot_hash(expected)?;
        ensure!(
            snapshot_hash(&bootstrap_plan(request)?.expected)? == expected_hash,
            "approved output does not match the bootstrap plan"
        );
        let controller = self.registered_controller(&device)?;
        let journal = self.lock_device(&controller)?;
        journal.check_bootstrap_allowed()?;
        controller
            .device
            .lock()
            .map_err(|_| anyhow!("mock session unavailable"))?
            .require_idle()?;
        let source = snapshot_hash(&request.snapshot)?;
        let permit = Permit {
            epoch: self.authority.trusted.epoch()?,
            device,
            generation: journal.state.progress.generation,
            expires_at,
            slot: request.slot,
            action: bootstrap_action(request),
            source,
            committed_source: source,
            expected: expected_hash,
        };
        self.publish_permit(id, permit)
    }

    pub fn approve_restore(
        &self,
        id: PermitId,
        attempt: PermitId,
        observed: &Snapshot,
        expires_at: u64,
    ) -> Result<()> {
        let bootstrap = self.approved_permit(attempt)?;
        let controller = self.registered_controller(&bootstrap.device)?;
        let journal = self.lock_device(&controller)?;
        let recovery = self.recovery_plan(&journal, attempt, &bootstrap)?;
        let source = snapshot_hash(observed)?;
        journal.check_recovery_source(attempt, observed, &recovery)?;
        let device = controller
            .device
            .lock()
            .map_err(|_| anyhow!("mock session unavailable"))?;
        ensure!(
            device.identity == bootstrap.device,
            "mock controller identity or firmware differs"
        );
        ensure!(
            device.read()? == observed,
            "live source differs from recovery approval"
        );
        device.require_idle()?;
        let committed_source = snapshot_hash(&device.committed_snapshot)
            .context("invalid committed recovery source")?;
        journal
            .check_recovery_source(attempt, &device.committed_snapshot, &recovery)
            .context("committed recovery source differs from the approved bootstrap lineage")?;
        let permit = Permit {
            epoch: self.authority.trusted.epoch()?,
            device: bootstrap.device,
            generation: journal.state.progress.generation,
            expires_at,
            slot: WRITABLE_SLOT,
            action: Action::Restore { attempt },
            source,
            committed_source,
            expected: bootstrap.source,
        };
        self.publish_permit(id, permit)
    }

    fn path(&self, id: PermitId, kind: &str) -> PathBuf {
        self.path.join(format!("{id:016x}.{kind}.json"))
    }

    fn device_paths(&self, device: &Identity) -> Result<(PathBuf, PathBuf, PathBuf)> {
        // A firmware change must not give the same controller a second lock.
        let identity = serde_json::to_vec(&(&device.model, &device.serial))?;
        let key = hex::encode(Sha256::digest(identity));
        Ok((
            self.path.join(format!("device-{key}.lock")),
            self.path.join(format!("device-{key}.json")),
            self.path.join(format!("device-{key}.uses")),
        ))
    }

    fn registered_controller(&self, device: &Identity) -> Result<Arc<RegisteredController>> {
        let (lock_path, _, _) = self.device_paths(device)?;
        self.authority
            .controllers
            .lock()
            .map_err(|_| anyhow!("mock controller registry unavailable"))?
            .get(&lock_path)
            .cloned()
            .context("no trusted controller head in this mock authority")
    }

    pub fn used_path(&self, device: &Identity, id: PermitId) -> Result<PathBuf> {
        let (_, _, uses) = self.device_paths(device)?;
        Ok(uses.join(used_name(id)))
    }

    fn lock_device<'a>(
        &'a self,
        controller: &'a RegisteredController,
    ) -> Result<DeviceJournal<'a>> {
        // Hold the registration lock before touching the disk journal and keep
        // it through consumption. Replacing the file cannot create a new lock.
        let registration = controller
            .registration
            .lock()
            .map_err(|_| anyhow!("trusted controller registration unavailable"))?;
        let state = self.authority.trusted.read(|authority| {
            authority
                .controllers
                .get(&controller.lock_path)
                .cloned()
                .context("missing trusted controller state")
        })?;
        let path = controller.lock_path.with_extension("json");
        let uses = controller.lock_path.with_extension("uses");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&controller.lock_path)
            .context("cannot open the registered controller lock")?;
        lock.lock()
            .context("cannot lock the mock controller journal")?;
        let checkpoint: DeviceProgress = self
            .read_record(&path)
            .context("cannot read the registered controller journal")?;
        let pending = state.pending.as_ref();
        let base = if let Some(pending) = pending {
            ensure!(
                checkpoint == state.progress || pending.matches(&checkpoint),
                "controller journal disagrees with the trusted pending update"
            );
            &state.progress
        } else {
            &checkpoint
        };
        self.check_consumptions(
            &uses,
            base.generation,
            pending.and_then(PendingUpdate::consumption),
        )?;
        let transitions = path.with_extension("transitions");
        self.check_transitions(&transitions, base, pending)?;
        ensure!(
            pending.is_some() || state.progress == checkpoint,
            "controller journal disagrees with the trusted head"
        );
        let mut journal = DeviceJournal {
            _lock: lock,
            _registration: registration,
            lock_path: &controller.lock_path,
            authority: &self.authority.trusted,
            staging: path.with_extension("staging"),
            path,
            uses,
            transitions,
            state,
        };
        journal.reconcile()?;
        Ok(journal)
    }

    fn check_consumptions(
        &self,
        directory: &Path,
        generation: u64,
        pending: Option<&PendingConsumption>,
    ) -> Result<()> {
        let pending_name = pending.map(|entry| used_name(entry.permit_id));
        let mut generations = BTreeSet::new();
        for entry in
            fs::read_dir(directory).context("cannot read controller consumption history")?
        {
            let entry = entry?;
            let used: PermitUse = self.read_record(&entry.path())?;
            if let Some(pending) = pending
                && pending_name.as_deref() == entry.file_name().to_str()
            {
                ensure!(
                    used == pending.used,
                    "record differs from the trusted consumption"
                );
                continue;
            }
            ensure!(
                (1..=generation).contains(&used.generation) && generations.insert(used.generation),
                "controller journal contradicts the consumption history"
            );
        }
        ensure!(
            u64::try_from(generations.len())? == generation,
            "controller consumption history is incomplete"
        );
        Ok(())
    }

    fn check_transitions(
        &self,
        directory: &Path,
        checkpoint: &DeviceProgress,
        pending: Option<&PendingUpdate>,
    ) -> Result<()> {
        let mut revisions = BTreeSet::new();
        for entry in fs::read_dir(directory).context("cannot read controller transition history")? {
            let entry = entry?;
            let transition: DeviceProgress = self.read_record(&entry.path())?;
            ensure!(
                entry.file_name() == transition_name(transition.revision).as_str(),
                "controller checkpoint contradicts the transition history"
            );
            if let Some(pending) = pending
                && transition.revision == pending.next.revision
            {
                ensure!(
                    pending.matches(&transition),
                    "transition differs from the trusted pending update"
                );
                continue;
            }
            ensure!(
                transition.revision <= checkpoint.revision && revisions.insert(transition.revision),
                "controller checkpoint contradicts the transition history"
            );
            if transition.revision == checkpoint.revision {
                ensure!(
                    transition == *checkpoint,
                    "controller checkpoint contradicts the transition history"
                );
            }
        }
        ensure!(
            u64::try_from(revisions.len())?.checked_sub(1) == Some(checkpoint.revision),
            "controller transition history is incomplete"
        );
        Ok(())
    }

    fn create_record(
        path: &Path,
        value: &impl Serialize,
        fail_at: Option<PermitSyncStep>,
    ) -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("cannot create experiment record {}", path.display()))?;
        serde_json::to_writer(&mut file, value)?;
        // Leave partial records in place so their paths remain reserved and
        // subsequent validation can reject an incomplete history.
        ensure!(
            fail_at != Some(PermitSyncStep::File),
            "injected permit file sync failure"
        );
        file.sync_all()?;
        let directory = File::open(path.parent().context("missing record directory")?)?;
        ensure!(
            fail_at != Some(PermitSyncStep::Directory),
            "injected permit directory sync failure"
        );
        directory.sync_all()?;
        Ok(())
    }

    fn record_completion(&self, attempt: PermitId, id: PermitId) -> CompletionStatus {
        match Self::create_record(&self.path(attempt, "complete"), &id, None) {
            Ok(()) => CompletionStatus::Verified,
            Err(error) => CompletionStatus::VerifiedWithMarkerError(error),
        }
    }

    fn read_record<T: DeserializeOwned>(&self, path: &Path) -> Result<T> {
        serde_json::from_reader(File::open(path)?).context("invalid experiment record")
    }

    pub fn fail_next_permit_sync(&self, step: PermitSyncStep) {
        *self.authority.permit_sync_failure.lock().unwrap() = Some(step);
    }

    pub fn fail_next_consumption(&self, fault: ConsumptionFault) {
        *self.authority.consumption_fault.lock().unwrap() = Some(fault);
    }

    pub fn fail_intent_checkpoint_sync(&self, page: u8) {
        *self.authority.intent_sync_failure.lock().unwrap() = Some(page);
    }

    fn take_intent_sync_failure(&self, page: u8) -> Result<bool> {
        let mut failure = self
            .authority
            .intent_sync_failure
            .lock()
            .map_err(|_| anyhow!("mock intent sync fixture unavailable"))?;
        Ok(*failure == Some(page) && failure.take().is_some())
    }

    fn publish_permit(&self, id: PermitId, permit: Permit) -> Result<()> {
        // A failed publication leaves the ID reserved. A complete file alone
        // cannot establish approval, even if it survives the failed sync.
        let trusted = &self.authority.trusted;
        trusted.update(|state| {
            ensure!(
                !state.permits.contains_key(&id),
                "permit ID already reserved"
            );
            state.permits.insert(id, None);
            Ok(())
        })?;
        let failure = self
            .authority
            .permit_sync_failure
            .lock()
            .map_err(|_| anyhow!("mock permit sync fixture unavailable"))?
            .take();
        Self::create_record(&self.path(id, "permit"), &permit, failure)?;
        trusted.update(|state| {
            state.permits.insert(id, Some(permit));
            Ok(())
        })
    }

    fn approved_permit(&self, id: PermitId) -> Result<Permit> {
        let permit: Permit = self
            .read_record(&self.path(id, "permit"))
            .context("no readable approval for this permit")?;
        self.authority.trusted.read(|state| {
            let issued = state
                .permits
                .get(&id)
                .and_then(Option::as_ref)
                .context("permit issuance is not confirmed")?;
            ensure!(
                *issued == permit,
                "permit file differs from the issued approval"
            );
            Ok(())
        })?;
        Ok(permit)
    }

    fn pending(&self, id: PermitId, now: u64) -> Result<Permit> {
        let permit = self.approved_permit(id)?;
        ensure!(now < permit.expires_at, "permit has expired");
        ensure!(
            !self.used_path(&permit.device, id)?.try_exists()?,
            "permit already used"
        );
        ensure!(
            permit.epoch == self.authority.trusted.epoch()?,
            "permit predates this authority session; issue a fresh permit"
        );
        Ok(permit)
    }

    fn recovery_plan(
        &self,
        journal: &DeviceJournal<'_>,
        attempt: PermitId,
        permit: &Permit,
    ) -> Result<RecoveryPlan> {
        let Action::Bootstrap { edits } = &permit.action else {
            bail!("recovery requires a bootstrap attempt");
        };
        ensure!(permit.slot == WRITABLE_SLOT, "invalid bootstrap slot");
        journal.recovery(attempt)?;
        let marker = self.path(attempt, "complete");
        match fs::symlink_metadata(&marker) {
            Ok(_) => bail!(
                "completion marker {} conflicts with NeedsRecovery in the controller journal",
                marker.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("cannot inspect completion marker {}", marker.display())
                });
            }
        }
        let used: PermitUse = self
            .read_record(&self.used_path(&permit.device, attempt)?)
            .context("no verified backup from an attempted write")?;
        ensure!(
            used.generation.checked_sub(1) == Some(permit.generation),
            "backup generation mismatch"
        );
        ensure!(
            snapshot_hash(&used.backup)? == permit.source,
            "backup hash mismatch"
        );
        let request = EditRequest {
            slot: permit.slot,
            snapshot: used.backup,
            edits: edits.clone(),
        };
        let bootstrap_expected = bootstrap_plan(&request)?.expected;
        ensure!(
            snapshot_hash(&bootstrap_expected)? == permit.expected,
            "bootstrap plan differs from the approved output"
        );
        Ok(RecoveryPlan {
            backup: request.snapshot,
            bootstrap_expected,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Command {
    InitialCommit,
    Write(u8),
    Init,
    FinalCommit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ProtocolPhase {
    Idle,
    Writing,
    ReadyToCommit,
}

#[derive(Debug)]
pub(super) enum CompletionStatus {
    Verified,
    // The verified snapshot and closed journal remain authoritative.
    VerifiedWithMarkerError(anyhow::Error),
}

#[derive(Clone, Copy)]
pub(super) enum Fault {
    DisconnectBeforeApply(Command),
    DisconnectAfter(Command),
    UnreadableAfterCommit,
    CorruptAfterCommit,
}

pub(super) struct MockDevice {
    pub identity: Identity,
    pub snapshot: Snapshot,
    pub committed_snapshot: Snapshot,
    pub commands: Vec<Command>,
    pub fault: Option<Fault>,
    pub readable: bool,
    pub protocol_phase: ProtocolPhase,
    uncertain_control: Option<Command>,
}

impl MockDevice {
    pub fn restart(&mut self) {
        self.snapshot = self.committed_snapshot.clone();
        self.protocol_phase = ProtocolPhase::Idle;
        self.uncertain_control = None;
        self.readable = true;
    }

    fn check_control_outcome(&self) -> Result<()> {
        if let Some(command) = self.uncertain_control {
            bail!("mock {command:?} outcome is unknown; restart and reread before proceeding");
        }
        Ok(())
    }

    fn require_idle(&self) -> Result<()> {
        self.check_control_outcome()?;
        ensure!(
            self.protocol_phase == ProtocolPhase::Idle,
            "mock protocol is not Idle ({:?}); restart and reread before proceeding",
            self.protocol_phase
        );
        Ok(())
    }

    fn read(&self) -> Result<&Snapshot> {
        self.check_control_outcome()?;
        ensure!(self.readable, "mock controller cannot be read");
        Ok(&self.snapshot)
    }

    fn send(&mut self, command: Command, apply: impl FnOnce(&mut Self)) -> Result<()> {
        self.commands.push(command);
        let reply_lost = match self.fault {
            Some(Fault::DisconnectBeforeApply(at)) if at == command => Some(false),
            Some(Fault::DisconnectAfter(at)) if at == command => Some(true),
            _ => None,
        };
        if reply_lost != Some(false) {
            apply(self);
        }
        if let Some(applied) = reply_lost {
            self.fault = None;
            self.readable = false;
            if !matches!(command, Command::Write(_)) {
                // The executor sees the same failure for both outcomes.
                self.uncertain_control = Some(command);
                bail!("mock {command:?} outcome is unknown; restart and reread before proceeding");
            }
            let when = if applied { "after" } else { "during" };
            bail!("mock connection lost {when} {command:?}");
        }
        Ok(())
    }

    fn write_slot(
        &mut self,
        expected: &Snapshot,
        pages: &BTreeSet<u8>,
        mut before_write: impl FnMut(u8) -> Result<()>,
    ) -> Result<()> {
        ensure!(
            self.protocol_phase == ProtocolPhase::Writing,
            "mock write requires initial COMMIT"
        );
        let index = usize::from(WRITABLE_SLOT - 1);
        for (page_index, id) in page_order(WRITABLE_SLOT).into_iter().enumerate() {
            if !pages.contains(&id) {
                continue;
            }
            before_write(id)?;
            self.send(Command::Write(id), |device| {
                device.snapshot[index].pages[page_index] =
                    expected[index].pages[page_index].clone();
            })?;
        }
        self.send(Command::Init, |device| {
            device.protocol_phase = ProtocolPhase::ReadyToCommit
        })?;
        ensure!(
            self.protocol_phase == ProtocolPhase::ReadyToCommit,
            "mock final COMMIT requires INIT"
        );
        self.send(Command::FinalCommit, |device| {
            device.committed_snapshot[index] = device.snapshot[index].clone();
            device.protocol_phase = ProtocolPhase::Idle;
        })?;
        match self.fault.take() {
            Some(Fault::UnreadableAfterCommit) => self.readable = false,
            Some(Fault::CorruptAfterCommit) => {
                // Simulate corruption in an untouched slot detectable only by full readback.
                let page = &mut self.snapshot[0].pages[0];
                let mut bytes = hex::decode(&page.hex)?;
                bytes[5] ^= 1;
                page.hex = hex::encode(bytes);
            }
            _ => {}
        }
        Ok(())
    }
}

pub(super) struct MockTransport(Arc<RegisteredController>);

impl MockTransport {
    pub fn device(&self) -> MutexGuard<'_, MockDevice> {
        self.0.device.lock().unwrap()
    }

    pub fn registration_busy(&self) -> bool {
        matches!(
            self.0.registration.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    }

    fn lock_device(
        &self,
        controller: &Arc<RegisteredController>,
    ) -> Result<MutexGuard<'_, MockDevice>> {
        ensure!(
            Arc::ptr_eq(&self.0, controller),
            "mock session belongs to a different controller registration"
        );
        self.0
            .device
            .lock()
            .map_err(|_| anyhow!("mock session unavailable"))
    }

    pub fn bootstrap(
        &self,
        store: &PermitStore,
        id: PermitId,
        request: &EditRequest,
        now: impl Fn() -> u64,
    ) -> Result<CompletionStatus> {
        let permit = store.pending(id, now())?;
        ensure!(
            permit.slot == request.slot && permit.action == bootstrap_action(request),
            "slot or assignments differ from approval"
        );
        ensure!(
            snapshot_hash(&request.snapshot)? == permit.source,
            "request source differs from approval"
        );
        let plan = bootstrap_plan(request)?;
        let controller = store.registered_controller(&permit.device)?;
        let mut journal = store.lock_device(&controller)?;
        journal.check_approval(&permit)?;
        journal.check_bootstrap_allowed()?;
        let mut device = self.lock_device(&controller)?;
        Self::execute(
            &mut device,
            &mut journal,
            store,
            id,
            &permit,
            WriteTarget::Bootstrap(&plan.expected),
            now,
        )?;
        journal.close(id)?;
        Ok(store.record_completion(id, id))
    }

    pub fn restore(
        &self,
        store: &PermitStore,
        id: PermitId,
        now: impl Fn() -> u64,
    ) -> Result<CompletionStatus> {
        let permit = store.pending(id, now())?;
        let Action::Restore { attempt } = permit.action else {
            bail!("separate recovery approval required");
        };
        let controller = store.registered_controller(&permit.device)?;
        let mut journal = store.lock_device(&controller)?;
        journal.check_approval(&permit)?;
        let mut device = self.lock_device(&controller)?;
        let bootstrap = store.approved_permit(attempt)?;
        ensure!(
            permit.device == bootstrap.device,
            "recovery device differs from backup"
        );
        let recovery = store.recovery_plan(&journal, attempt, &bootstrap)?;
        Self::execute(
            &mut device,
            &mut journal,
            store,
            id,
            &permit,
            WriteTarget::Restore {
                attempt,
                plan: &recovery,
            },
            now,
        )?;
        journal.close(attempt)?;
        Ok(store.record_completion(attempt, id))
    }

    fn execute(
        device: &mut MockDevice,
        journal: &mut DeviceJournal<'_>,
        store: &PermitStore,
        id: PermitId,
        permit: &Permit,
        target: WriteTarget<'_>,
        now: impl Fn() -> u64,
    ) -> Result<()> {
        ensure!(permit.slot == WRITABLE_SLOT, "invalid approved slot");
        ensure!(
            device.identity == permit.device,
            "mock controller identity or firmware differs"
        );
        let before = device.read()?;
        ensure!(
            snapshot_hash(before)? == permit.source,
            "live source differs from approval"
        );
        let committed = &device.committed_snapshot;
        ensure!(
            snapshot_hash(committed).context("invalid committed source")?
                == permit.committed_source,
            "committed source differs from approval"
        );
        let (expected, pages) = match target {
            WriteTarget::Bootstrap(expected) => {
                ensure!(
                    committed == before,
                    "committed snapshot differs from the bootstrap source"
                );
                verify_untouched_slots(before, expected)?;
                ensure!(before != expected, "target slot already matches");
                (expected, page_order(WRITABLE_SLOT).into_iter().collect())
            }
            WriteTarget::Restore { attempt, plan } => {
                journal.check_recovery_source(attempt, before, plan)?;
                journal
                    .check_recovery_source(attempt, committed, plan)
                    .context(
                        "committed recovery source differs from the approved bootstrap lineage",
                    )?;
                (
                    &plan.backup,
                    journal.recovery(attempt)?.attempted_pages.clone(),
                )
            }
        };
        ensure!(
            snapshot_hash(expected)? == permit.expected,
            "expected output differs from approval"
        );
        let needs_write = before != expected;
        ensure!(
            needs_write || committed == expected,
            "visible backup is not committed; reconcile after a mock restart"
        );
        // Both paths require a confirmed terminal phase. Check before consumption
        // while holding the same device guard through completion or initial COMMIT.
        device.require_idle()?;
        ensure!(
            now() < permit.expires_at,
            "permit expired before consumption"
        );
        let fault = store
            .authority
            .consumption_fault
            .lock()
            .map_err(|_| anyhow!("mock consumption fixture unavailable"))?
            .take();
        journal.consume(id, before, fault)?;
        ensure!(
            now() < permit.expires_at,
            "permit expired before mock write"
        );
        // A recovery can close without commands once both snapshots match in Idle.
        if !needs_write {
            return Ok(());
        }
        device.send(Command::InitialCommit, |device| {
            device.protocol_phase = ProtocolPhase::Writing
        })?;
        device.write_slot(expected, &pages, |page| {
            if matches!(permit.action, Action::Bootstrap { .. }) {
                let fail_sync = store.take_intent_sync_failure(page)?;
                journal.mark_page_write_intent(id, page, fail_sync)?;
            }
            Ok(())
        })?;
        ensure!(
            device.read()? == expected,
            "mock readback differs from expected snapshot"
        );
        ensure!(
            &device.committed_snapshot == expected,
            "mock committed snapshot differs from expected snapshot"
        );
        Ok(())
    }
}
