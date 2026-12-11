//! Durable evidence for an interrupted profile write. Records are never replayed.
use std::{
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::Read,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use elite_profiles::{ApplyRequest, Snapshot, decode_snapshot, plan_for_write};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Attempt {
    apply: ApplyRequest,
    expected: Snapshot,
    #[serde(skip)]
    pub(crate) backup: Option<PathBuf>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Comparison {
    OtherDevice,
    Original,
    Expected,
    Partial(Vec<String>),
    Diverged(Vec<String>),
}

impl Attempt {
    pub(crate) fn new(apply: ApplyRequest) -> Result<Self> {
        let expected = plan_for_write(&apply.request)?.expected;
        Ok(Self {
            apply,
            expected,
            backup: None,
        })
    }

    pub(crate) fn edits(&self) -> &[elite_profiles::Edit] {
        &self.apply.request.edits
    }

    // Only a successful apply on the same libusb handle may return a new
    // Darwin session after reattachment. Independent reads always require
    // the original identity, including the session for serial-less devices.
    pub(crate) fn verifies_apply(&self, returned: &str, actual: &Snapshot) -> bool {
        actual == &self.expected
            && (returned == self.apply.device_id
                || (self.apply.device_id.starts_with("session-")
                    && returned.starts_with("session-")))
    }

    pub(crate) fn compare(&self, id: &str, actual: &Snapshot) -> Comparison {
        if self.apply.device_id != id {
            return Comparison::OtherDevice;
        }
        let before = &self.apply.request.snapshot;
        if actual == before {
            return Comparison::Original;
        }
        if actual == &self.expected {
            return Comparison::Expected;
        }
        // Only canonical snapshots from describe() enter this comparison.
        let mut different = Vec::new();
        let mut unexpected = false;
        for ((old, goal), seen) in before.iter().zip(&self.expected).zip(actual) {
            for ((old, goal), seen) in old.pages.iter().zip(&goal.pages).zip(&seen.pages) {
                if seen != goal {
                    different.push(format!("0x{}", goal.page_id));
                    unexpected |= seen != old;
                }
            }
        }
        if unexpected {
            Comparison::Diverged(different)
        } else {
            Comparison::Partial(different)
        }
    }

    pub(crate) fn persist(&mut self, backup: &Path) -> Result<()> {
        let directory = backup.parent().context("Missing backup directory")?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer_pretty(&mut file, self)?;
        file.as_file().sync_all()?;
        file.persist_noclobber(backup.with_extension("pending"))?;
        File::open(directory)?.sync_all()?;
        self.backup = Some(backup.to_owned());
        Ok(())
    }

    pub(crate) fn finish(&self, outcome: Outcome) -> Result<()> {
        if let Some(backup) = &self.backup {
            let source = backup.with_extension("pending");
            let target = backup.with_extension(outcome.extension());
            // Retrying after a failed directory sync is safe only for this record.
            let exists = source.try_exists()?;
            self.check_record(if exists { &source } else { &target })?;
            if exists {
                let from = CString::new(source.as_os_str().as_encoded_bytes())?;
                let to = CString::new(target.as_os_str().as_encoded_bytes())?;
                // SAFETY: both NUL-terminated paths live through the call. macOS
                // rejects an existing destination atomically, including symlinks.
                if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
            File::open(backup.parent().context("Missing backup directory")?)?.sync_all()?;
        }
        Ok(())
    }

    fn check_record(&self, path: &Path) -> Result<()> {
        let actual = Self::read_record(path)?;
        ensure!(
            actual.apply == self.apply && actual.expected == self.expected,
            "Recovery record changed"
        );
        Ok(())
    }

    // A second window may have acknowledged the same attempt since startup.
    // Never infer closure from a missing file alone.
    pub(crate) fn already_closed(&self) -> Result<bool> {
        let Some(backup) = &self.backup else {
            return Ok(false);
        };
        if backup.with_extension("pending").try_exists()? {
            return Ok(false);
        }
        for outcome in [
            Outcome::Archived,
            Outcome::Matched,
            Outcome::Original,
            Outcome::Cancelled,
            Outcome::Verified,
        ] {
            let path = backup.with_extension(outcome.extension());
            if path.try_exists()? {
                self.check_record(&path)?;
                File::open(backup.parent().context("Missing backup directory")?)?.sync_all()?;
                return Ok(true);
            }
        }
        anyhow::bail!("Recovery record missing for {}", backup.display())
    }

    fn read_record(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= 32768,
            "Invalid recovery file"
        );
        Ok(serde_json::from_reader(file.take(32769))?)
    }

    fn load(path: PathBuf) -> Result<Self> {
        let mut record = Self::read_record(&path)?;
        ensure!(
            !record.apply.device_id.is_empty(),
            "Missing device identifier"
        );
        decode_snapshot(&record.expected)?;
        ensure!(
            plan_for_write(&record.apply.request)?.expected == record.expected,
            "The recovery file no longer matches its plan"
        );
        record.backup = Some(path.with_extension("json"));
        Ok(record)
    }
}

pub(crate) enum Outcome {
    Verified,
    Cancelled,
    Original,
    Matched,
    Archived,
}

impl Outcome {
    fn extension(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Cancelled => "cancelled",
            Self::Original => "original",
            Self::Matched => "matched",
            Self::Archived => "unverified",
        }
    }
}

// Lock the directory itself so a second app cannot treat an in-flight
// attempt as interrupted. The kernel releases the lock if the writer exits.
fn lock_directory(directory: &Path) -> Result<File> {
    let guard = File::open(directory)?;
    guard
        .try_lock()
        .context("Cannot lock Backups. Another Elite Studio window may be saving.")?;
    Ok(guard)
}

pub(crate) fn begin_write(directory: &Path) -> Result<File> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let guard = lock_directory(directory)?;
    ensure!(
        pending_files(directory)?.is_empty(),
        "A previous write needs verification. Read from USB before saving again."
    );
    Ok(guard)
}

pub(crate) fn pending(directory: &Path) -> Result<Vec<Attempt>> {
    if !directory.try_exists()? {
        return Ok(Vec::new());
    }
    let _guard = lock_directory(directory)?;
    pending_files(directory)?
        .into_iter()
        .map(|path| {
            Attempt::load(path.clone()).with_context(|| format!("Cannot check {}", path.display()))
        })
        .collect()
}

fn pending_files(directory: &Path) -> Result<Vec<PathBuf>> {
    let entries = fs::read_dir(directory)?;
    let mut files = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("xbox-elite-profiles-") && n.ends_with(".pending"))
        {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use elite_profiles::{Edit, EditRequest};
    fn attempt() -> Attempt {
        Attempt::new(ApplyRequest {
            device_id: "serial-a".into(),
            request: EditRequest {
                slot: 3,
                snapshot: serde_json::from_str(include_str!(
                    "../helper/testdata/profiles-before.json"
                ))
                .unwrap(),
                edits: vec![Edit {
                    input: "P1".into(),
                    output: "pad:4".into(),
                }],
            },
        })
        .unwrap()
    }

    #[test]
    fn restart_distinguishes_every_prefix_and_out_of_slot_changes() {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("xbox-elite-profiles-test.json");
        let mut record = attempt();
        record.persist(&backup).unwrap();
        drop(record);
        let record = pending(dir.path()).unwrap().pop().unwrap();
        let mut seen = record.apply.request.snapshot.clone();
        assert_eq!(record.compare("serial-b", &seen), Comparison::OtherDevice);
        assert_eq!(record.compare("serial-a", &seen), Comparison::Original);
        for i in 0..4 {
            seen[2].pages[i] = record.expected[2].pages[i].clone();
            if i < 3 {
                assert!(
                    matches!(record.compare("serial-a", &seen), Comparison::Partial(ids) if ids.len() == 3-i)
                );
            }
        }
        assert_eq!(record.compare("serial-a", &seen), Comparison::Expected);
        seen[0].pages[0].hex.replace_range(..2, "10");
        assert!(matches!(
            record.compare("serial-a", &seen),
            Comparison::Diverged(_)
        ));
        record.finish(Outcome::Archived).unwrap();
        assert!(pending(dir.path()).unwrap().is_empty());
        assert!(backup.with_extension("unverified").exists());
    }

    #[test]
    fn only_a_verified_apply_can_follow_a_renumbered_session() {
        let mut record = attempt();
        assert!(!record.verifies_apply("serial-b", &record.expected));
        record.apply.device_id = "session-a".into();
        assert!(record.verifies_apply("session-b", &record.expected));
        assert!(!record.verifies_apply("session-b", &record.apply.request.snapshot));
        assert_eq!(
            record.compare("session-b", &record.expected),
            Comparison::OtherDevice
        );
    }

    #[test]
    fn corrupted_recovery_is_not_silently_accepted() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("xbox-elite-profiles-test.pending"), b"{}").unwrap();
        assert!(pending(dir.path()).is_err());
    }
    #[test]
    fn cycle2_live_writer_and_interrupted_write_block_a_second_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("xbox-elite-profiles-test.json");
        let guard = begin_write(dir.path()).unwrap();
        assert!(begin_write(dir.path()).is_err());
        let mut record = attempt();
        record.persist(&path).unwrap();
        assert!(pending(dir.path()).is_err());
        drop(guard);
        assert!(begin_write(dir.path()).is_err());
        assert_eq!(pending(dir.path()).unwrap().len(), 1);
        record.finish(Outcome::Original).unwrap();
        record.finish(Outcome::Original).unwrap();
        assert!(begin_write(dir.path()).is_ok());
    }

    #[test]
    fn cycle2_finalize_never_overwrites_existing_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("xbox-elite-profiles-test.json");
        let mut record = attempt();
        record.persist(&path).unwrap();
        fs::write(path.with_extension("matched"), b"original evidence").unwrap();
        assert!(record.finish(Outcome::Matched).is_err());
        assert_eq!(
            fs::read(path.with_extension("matched")).unwrap(),
            b"original evidence"
        );
        assert!(path.with_extension("pending").exists());
    }

    #[test]
    fn cycle2_missing_journal_is_not_confirmed_by_unrelated_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("xbox-elite-profiles-test.json");
        let mut record = attempt();
        record.persist(&path).unwrap();
        fs::rename(
            path.with_extension("pending"),
            path.with_extension("original"),
        )
        .unwrap();
        fs::write(path.with_extension("original"), b"not the attempt").unwrap();
        assert!(record.finish(Outcome::Original).is_err());
        assert!(record.already_closed().is_err());
        let mut other = attempt();
        other.apply.device_id = "serial-b".into();
        fs::write(
            path.with_extension("original"),
            serde_json::to_vec(&other).unwrap(),
        )
        .unwrap();
        assert!(record.already_closed().is_err());
        assert!(record.finish(Outcome::Original).is_err());
    }
}
