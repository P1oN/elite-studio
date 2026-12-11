use super::{ControllerState, Permit, PermitId, stage_record};
use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Mutex,
};

const LOCK: &str = "authority.lock";
const STATE: &str = "authority.json";

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TrustedState {
    journal: PathBuf,
    pub epoch: u64,
    pub permits: BTreeMap<PermitId, Option<Permit>>,
    pub controllers: BTreeMap<PathBuf, ControllerState>,
}

pub(super) struct Authority {
    directory: PathBuf,
    _lock: File,
    state: Mutex<Option<TrustedState>>,
}

impl Authority {
    fn initial_state(journal: PathBuf) -> TrustedState {
        TrustedState {
            journal,
            epoch: 0,
            permits: BTreeMap::new(),
            controllers: BTreeMap::new(),
        }
    }

    pub fn create(journal: &Path, directory: &Path) -> Result<Self> {
        ensure!(
            fs::read_dir(journal)?.next().transpose()?.is_none(),
            "cannot create an authority for an existing mock journal"
        );
        ensure!(
            fs::read_dir(directory)?.next().transpose()?.is_none(),
            "cannot replace an existing trusted mock authority"
        );
        let lock = Self::lock(directory, true)?;
        let state = Self::initial_state(journal.to_owned());
        stage_record(directory, &state)?.persist_noclobber(directory.join(STATE))?;
        File::open(directory)?.sync_all()?;
        Ok(Self::durable(directory, lock, state))
    }

    pub fn open(journal: &Path, directory: &Path) -> Result<Self> {
        let lock = Self::lock(directory, false)?;
        let state: TrustedState = serde_json::from_reader(
            File::open(directory.join(STATE)).context("trusted mock authority is missing")?,
        )
        .context("invalid trusted mock authority")?;
        ensure!(
            state.journal == journal,
            "trusted authority journal path differs"
        );
        let authority = Self::durable(directory, lock, state);
        // Outstanding approvals are scoped to the session that issued them.
        // Keep their IDs and lineage for recovery across restarts.
        authority.update(|state| {
            state.epoch = state
                .epoch
                .checked_add(1)
                .context("authority epoch exhausted")?;
            Ok(())
        })?;
        Ok(authority)
    }

    fn lock(directory: &Path, create: bool) -> Result<File> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(create)
            .mode(0o600)
            .open(directory.join(LOCK))
            .context("cannot open trusted mock authority lock")?;
        lock.try_lock()
            .context("trusted mock authority is already open")?;
        Ok(lock)
    }

    fn durable(directory: &Path, lock: File, state: TrustedState) -> Self {
        Self {
            directory: directory.to_owned(),
            _lock: lock,
            state: Mutex::new(Some(state)),
        }
    }

    pub fn epoch(&self) -> Result<u64> {
        self.read(|state| Ok(state.epoch))
    }

    pub fn read<T>(&self, read: impl FnOnce(&TrustedState) -> Result<T>) -> Result<T> {
        let guard = self
            .state
            .lock()
            .map_err(|_| anyhow!("trusted mock authority unavailable"))?;
        read(
            guard
                .as_ref()
                .context("trusted mock authority requires reopening after a storage error")?,
        )
    }

    pub fn update<T>(&self, update: impl FnOnce(&mut TrustedState) -> Result<T>) -> Result<T> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| anyhow!("trusted mock authority unavailable"))?;
        let mut next = guard
            .as_ref()
            .context("trusted mock authority requires reopening after a storage error")?
            .clone();
        let result = update(&mut next)?;
        // Either version may be readable after a sync error. Freeze the
        // session so no command can depend on an ambiguous publication.
        *guard = None;
        stage_record(&self.directory, &next)?
            .persist(self.directory.join(STATE))
            .context("cannot publish trusted mock authority")?;
        File::open(&self.directory)?
            .sync_all()
            .context("cannot sync trusted mock authority")?;
        *guard = Some(next);
        Ok(result)
    }
}
