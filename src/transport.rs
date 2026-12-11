use std::{
    fmt,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, OpenOptionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, TrySendError},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use elite_profiles::{
    ApplyRequest, DeviceSnapshot, EditRequest, MAX_REQUEST_BYTES, ReadResult, Snapshot,
    WRITABLE_SLOT, describe,
};
use sha2::{Digest, Sha256};

use crate::{
    diagnostics::{event, timed},
    recovery::{self, Attempt},
    usb_paddles::wire::Message,
};

const HELPER: &str = "elite-studio-profile";
const MAX_HELPER_SIZE: u64 = 16 * 1024 * 1024;
const HELPER_SHA256: Option<&str> = option_env!("ELITE_STUDIO_HELPER_SHA256");
const VERIFY_AND_RUN: &str = include_str!("../packaging/run-verified-helper.pl");

const AUTHORIZE: &str = r#"
on run argv
    set verifier to item 1 of argv
    set helperPath to item 2 of argv
    set digest to item 3 of argv
    set operation to item 4 of argv
    set commandLine to "exec /usr/bin/env -i PATH=/usr/bin:/bin /usr/bin/perl -e " & quoted form of verifier & " -- " & quoted form of helperPath & " " & quoted form of digest
    if operation is "read" and (count of argv) is 4 then
        set commandLine to commandLine & " read"
    else if operation is "usb-input" and (count of argv) is 5 then
        set commandLine to commandLine & " usb-input " & quoted form of (item 5 of argv)
    else if operation is "apply" and (count of argv) is 5 then
        set commandLine to commandLine & " apply " & quoted form of (item 5 of argv)
    else if operation is "firmware" and (count of argv) is 5 then
        set commandLine to commandLine & " firmware " & quoted form of (item 5 of argv)
    else
        error "Unsupported Elite Studio request"
    end if
    return do shell script commandLine with administrator privileges without altering line endings
end run
"#;

pub(crate) struct LoadedProfiles {
    pub(crate) read: ReadResult,
    pub(crate) device_id: String,
}

impl LoadedProfiles {
    fn from_device(result: DeviceSnapshot) -> Result<Self> {
        ensure!(
            !result.device_id.is_empty(),
            "Помощник не вернул идентификатор устройства"
        );
        Ok(Self {
            read: describe(result.snapshot, result.active_slot)?,
            device_id: result.device_id,
        })
    }
}

pub(crate) struct WriteOutcome {
    pub(crate) profiles: LoadedProfiles,
    pub(crate) backup: PathBuf,
}

#[derive(Debug)]
pub(crate) enum WriteError {
    BeforeWrite(anyhow::Error),
    RecoveryBlocked(anyhow::Error),
    RefreshRequired(anyhow::Error, Box<Attempt>),
}

#[derive(Debug)]
pub(crate) struct PreflightRejected(String);

impl fmt::Display for PreflightRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PreflightRejected {}

#[derive(Debug)]
pub(crate) struct AuthorizationCancelled;

impl fmt::Display for AuthorizationCancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Authorization cancelled. No changes were made.")
    }
}

impl std::error::Error for AuthorizationCancelled {}

pub(crate) fn read_profiles() -> Result<LoadedProfiles> {
    let (helper, digest) = verified_helper()?;
    LoadedProfiles::from_device(authorized(&helper, digest, "read", None)?)
}

pub(crate) fn firmware(
    request: &crate::firmware_wire::Request,
) -> Result<Vec<crate::firmware_wire::Component>> {
    let (helper, digest) = verified_helper()?;
    let json = serde_json::to_string(request)?;
    let output = spawn_authorized(&helper, digest, "firmware", Some(&json))?
        .wait_with_output()
        .context("Could not wait for the firmware helper")?;
    authorized_output(&output)?;
    serde_json::from_slice(&output.stdout).context("Invalid firmware helper response")
}

pub(crate) fn commit_edit(
    request: EditRequest,
    device_id: String,
) -> Result<WriteOutcome, WriteError> {
    if request.slot != WRITABLE_SLOT || device_id.is_empty() {
        return Err(WriteError::BeforeWrite(anyhow::anyhow!(
            "Для записи слота 3 нужен снимок выбранного контроллера."
        )));
    }
    let (helper, digest) = verified_helper().map_err(WriteError::BeforeWrite)?;
    let bound = ApplyRequest { request, device_id };
    let json =
        serde_json::to_string(&bound).map_err(|error| WriteError::BeforeWrite(error.into()))?;
    if json.len() > MAX_REQUEST_BYTES {
        return Err(WriteError::BeforeWrite(anyhow::anyhow!(
            "Profile request exceeds the size limit."
        )));
    }
    let directory = backup_directory().map_err(WriteError::BeforeWrite)?;
    let _guard = recovery::begin_write(&directory).map_err(WriteError::RecoveryBlocked)?;
    let backup = timed(
        "gui.backup",
        bound.request.snapshot.len(),
        || -> Result<_> {
            let mut attempt = Attempt::new(bound.clone())?;
            let path = save_backup_in(&bound.request.snapshot, directory)?;
            attempt.persist(&path)?;
            Ok((path, attempt))
        },
    )
    .map_err(WriteError::BeforeWrite)?;
    let (backup, attempt) = backup;
    let result =
        authorized(&helper, digest, "apply", Some(&json)).and_then(LoadedProfiles::from_device);
    let profiles = match result {
        Ok(profiles) => {
            if !attempt.verifies_apply(&profiles.device_id, &profiles.read.snapshot) {
                return Err(WriteError::RefreshRequired(
                    anyhow::anyhow!(
                        "Helper response differs from the expected snapshot or device."
                    ),
                    Box::new(attempt),
                ));
            }
            if let Err(error) = attempt.finish(recovery::Outcome::Verified) {
                return Err(WriteError::RefreshRequired(
                    error.context("Verified, but could not close the recovery record"),
                    Box::new(attempt),
                ));
            }
            profiles
        }
        Err(error) if error.is::<AuthorizationCancelled>() || error.is::<PreflightRejected>() => {
            if let Err(error) = attempt.finish(recovery::Outcome::Cancelled) {
                return Err(WriteError::RefreshRequired(
                    error.context("No pages written. Could not close the recovery record"),
                    Box::new(attempt),
                ));
            }
            return Err(WriteError::BeforeWrite(error));
        }
        Err(error) => return Err(WriteError::RefreshRequired(error, Box::new(attempt))),
    };
    Ok(WriteOutcome { profiles, backup })
}

fn authorized(
    helper: &Path,
    digest: &str,
    operation: &str,
    data: Option<&str>,
) -> Result<DeviceSnapshot> {
    event("gui.authorized_helper", "start", Duration::ZERO, 0);
    let started = Instant::now();
    let result = run_authorized(helper, digest, operation, data);
    let outcome = match &result {
        Ok(_) => "ok",
        Err(error) if error.is::<AuthorizationCancelled>() => "cancelled",
        Err(_) => "error",
    };
    event("gui.authorized_helper", outcome, started.elapsed(), 0);
    result
}

fn run_authorized(
    helper: &Path,
    digest: &str,
    operation: &str,
    data: Option<&str>,
) -> Result<DeviceSnapshot> {
    let output = spawn_authorized(helper, digest, operation, data)?
        .wait_with_output()
        .context("Не удалось дождаться ответа macOS")?;
    response(output)
}

fn spawn_authorized(
    helper: &Path,
    digest: &str,
    operation: &str,
    data: Option<&str>,
) -> Result<Child> {
    let mut command = if operation == "firmware" {
        let mut command = Command::new("/usr/bin/caffeinate");
        command.args(["-i", "/usr/bin/osascript"]);
        command
    } else {
        Command::new("/usr/bin/osascript")
    };
    command
        .arg("-s")
        .arg("h")
        .arg("-")
        .arg(VERIFY_AND_RUN)
        .arg(helper)
        .arg(digest)
        .arg(operation)
        .current_dir("/")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.args(data);
    let mut child = command
        .spawn()
        .context("Не удалось запросить авторизацию macOS")?;
    child
        .stdin
        .take()
        .context("Не удалось открыть канал авторизации macOS")?
        .write_all(AUTHORIZE.as_bytes())
        .context("Не удалось передать запрос авторизации")?;
    Ok(child)
}

pub(crate) fn monitor_usb(stop: &AtomicBool, reports: SyncSender<Message>) -> Result<()> {
    let (helper, digest) = verified_helper()?;
    let directory = tempfile::Builder::new()
        .prefix("elite-usb-")
        .rand_bytes(12)
        .tempdir_in("/private/tmp")?;
    let socket = directory.path().join("reports.sock");
    let listener = UnixListener::bind(&socket)?;
    listener.set_nonblocking(true)?;
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    let mut child = spawn_authorized(
        &helper,
        digest,
        "usb-input",
        Some(socket.to_str().context("Invalid monitor socket path")?),
    )?;
    let relay = relay_reports(listener, &mut child, stop, &reports);
    // The stream has closed. Wait until the helper has released the controller.
    let output = child.wait_with_output()?;
    relay?;
    match authorized_output(&output) {
        Err(error) if error.is::<AuthorizationCancelled>() => Ok(()),
        result => result,
    }
}

fn relay_reports(
    listener: UnixListener,
    child: &mut Child,
    stop: &AtomicBool,
    reports: &SyncSender<Message>,
) -> Result<()> {
    let mut peer = None;
    let mut bytes = Message::default();
    let mut filled = 0;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if peer.is_none() {
            match listener.accept() {
                Ok((stream, _)) if privileged_peer(&stream) => {
                    stream.set_nonblocking(true)?;
                    peer = Some(stream);
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(stream) = &mut peer {
            match stream.read(&mut bytes[filled..]) {
                Ok(0) => {
                    ensure!(filled == 0, "Incomplete USB input message");
                    return Ok(());
                }
                Ok(count) => {
                    filled += count;
                    if filled == bytes.len() {
                        match reports.try_send(bytes) {
                            Ok(()) => (),
                            Err(TrySendError::Disconnected(_)) => return Ok(()),
                            Err(TrySendError::Full(_)) => {
                                bail!("USB input queue full. Test stopped. Counts are incomplete.")
                            }
                        }
                        filled = 0;
                    }
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
        }
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn privileged_peer(stream: &UnixStream) -> bool {
    let mut uid = 0;
    let mut gid = 0;
    let result = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    result == 0 && uid == 0
}

/// Exercise the packaged application's helper pin and editor planner without
/// initializing AppKit, network access or a controller.
pub(crate) fn offline_preview() -> Result<()> {
    verified_helper()?;
    let mut bytes = Vec::new();
    io::stdin()
        .take(MAX_REQUEST_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_REQUEST_BYTES,
        "Profile request too large"
    );
    let request = serde_json::from_slice(&bytes)?;
    serde_json::to_writer(io::stdout(), &elite_profiles::plan(&request)?.preview)?;
    Ok(())
}

fn verified_helper() -> Result<(PathBuf, &'static str)> {
    let expected = HELPER_SHA256
        .context("Запустите Elite Studio.app, собранную через scripts/build-app.sh.")?;
    let executable = std::env::current_exe().context("Не удалось найти пакет Elite Studio")?;
    let Some(contents) = executable.parent().and_then(|p| p.parent()) else {
        bail!("Запустите приложение из пакета Elite Studio.app");
    };
    let helper = contents.join("Helpers").join(HELPER);
    verify_helper(&helper, expected)?;
    Ok((helper, expected))
}

fn verify_helper(path: &Path, expected: &str) -> Result<()> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("Не удалось открыть помощник профилей из пакета Elite Studio.app")?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && (1..=MAX_HELPER_SIZE).contains(&metadata.len()),
        "Некорректный файл помощника профилей."
    );
    let mut hash = Sha256::new();
    let len = std::io::copy(&mut file.take(MAX_HELPER_SIZE + 1), &mut hash)?;
    ensure!(
        len <= MAX_HELPER_SIZE && format!("{:x}", hash.finalize()) == expected,
        "Контрольная сумма помощника профилей не совпала. Пересоберите Elite Studio.app."
    );
    Ok(())
}

fn response(output: Output) -> Result<DeviceSnapshot> {
    authorized_output(&output)?;
    serde_json::from_slice(&output.stdout).context("Получен неполный или неверный ответ помощника")
}

fn authorized_output(output: &Output) -> Result<()> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        if let Some(message) = detail
            .strip_suffix("(78)")
            .and_then(|text| text.split_once("ELITE_BEFORE_WRITE: ").map(|(_, why)| why))
        {
            return Err(PreflightRejected(message.trim().to_owned()).into());
        }
        if detail.ends_with("(-128)") {
            return Err(AuthorizationCancelled.into());
        }
        if detail.is_empty() {
            bail!(
                "Помощник профилей завершился с ошибкой ({}).",
                output.status
            );
        }
        bail!("{detail}");
    }
    Ok(())
}

pub(crate) fn backup_directory() -> Result<PathBuf> {
    Ok(std::env::home_dir()
        .context("Home directory unavailable")?
        .join("Library/Application Support/Elite Studio/Backups"))
}

fn save_backup_in(snapshot: &Snapshot, directory: PathBuf) -> Result<PathBuf> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)
        .context("Не удалось открыть папку резервных копий")?;
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let path = directory.join(format!(
        "xbox-elite-profiles-{timestamp}-{}.json",
        std::process::id()
    ));
    let content = serde_json::to_vec_pretty(snapshot)?;
    let mut file = tempfile::NamedTempFile::new_in(&directory)
        .context("Не удалось создать резервную копию")?;
    file.write_all(&content)
        .and_then(|()| file.as_file().sync_all())
        .context("Не удалось сохранить резервную копию")?;
    file.persist_noclobber(&path)
        .context("Не удалось завершить резервную копию")?;
    fs::File::open(&directory)?.sync_all()?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn backup_contains_the_exact_requested_snapshot_in_a_user_only_file() {
        let snapshot =
            serde_json::from_str(include_str!("../helper/testdata/profiles-before.json"))
                .expect("valid source fixture");
        let path = save_backup_in(&snapshot, std::env::temp_dir()).expect("save snapshot");
        let bytes = fs::read(&path);
        let mode = fs::metadata(&path).map(|meta| meta.permissions().mode() & 0o777);
        fs::remove_file(&path).expect("remove test backup");
        let saved: Snapshot =
            serde_json::from_slice(&bytes.expect("read backup")).expect("decode backup");
        assert_eq!(saved, snapshot);
        assert_eq!(mode.expect("get backup permissions"), 0o600);
    }
    #[test]
    fn user_cancel_before_authorization_is_distinct_from_helper_failure() {
        use std::os::unix::process::ExitStatusExt;
        let failed = |stderr: &[u8]| Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: vec![],
            stderr: stderr.to_vec(),
        };
        let cancel = response(failed(b"execution error: User canceled. (-128)\n")).unwrap_err();
        assert!(cancel.is::<AuthorizationCancelled>());
        let preflight =
            response(failed(b"execution error: ELITE_BEFORE_WRITE: stale (78)\n")).unwrap_err();
        assert!(preflight.is::<PreflightRejected>());
        let unrelated = response(failed(b"execution error: unrelated (78)\n")).unwrap_err();
        assert!(!unrelated.is::<PreflightRejected>());
        let other = response(failed(b"execution error: USB disconnected (1)\n")).unwrap_err();
        assert!(!other.is::<AuthorizationCancelled>());
    }

    fn fixture_digest(contents: &[u8]) -> String {
        format!("{:x}", Sha256::digest(contents))
    }

    #[test]
    #[ignore = "opens the real macOS administrator authorization dialog"]
    fn authorization_preserves_the_complete_raw_json_argument() {
        let directory = tempfile::tempdir().unwrap();
        let helper = directory.path().join("JSON verifier's fixture");
        let bytes = br#"#!/bin/sh
set -eu
[ "$1" = apply ]
digest=$(printf '%s' "$2" | /usr/bin/shasum -a 256)
printf '{"device_id":"%s-%s","active_slot":null,"snapshot":[]}' "$(/usr/bin/id -u)" "${digest%% *}"
"#;
        fs::write(&helper, bytes).unwrap();
        let request = ApplyRequest {
            device_id: "Контроллер ' A".into(),
            request: EditRequest {
                slot: WRITABLE_SLOT,
                snapshot: serde_json::from_str(include_str!(
                    "../helper/testdata/profiles-before.json"
                ))
                .unwrap(),
                edits: vec![elite_profiles::Edit {
                    input: "P1".into(),
                    output: "key:9".into(),
                }],
            },
        };
        let json = serde_json::to_string_pretty(&request).unwrap();
        let reply = authorized(&helper, &fixture_digest(bytes), "apply", Some(&json)).unwrap();
        assert_eq!(
            reply.device_id,
            format!("0-{}", fixture_digest(json.as_bytes()))
        );
    }

    fn run_fixture_verifier(
        helper: &Path,
        digest: &str,
        operation: &str,
        payload: &[&str],
    ) -> Output {
        // The production AppleScript and POSIX quoting are exercised here
        // with elevation removed and no real USB helper in the command.
        let script = AUTHORIZE.replace(" with administrator privileges", "");
        let mut child = Command::new("/usr/bin/osascript")
            .args(["-s", "h", "-"])
            .arg(VERIFY_AND_RUN)
            .arg(helper)
            .args([digest, operation])
            .args(payload)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("fixture AppleScript starts");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    #[test]
    fn authorization_runs_the_verified_bytes_from_a_private_copy() {
        let directory = tempfile::Builder::new()
            .prefix("Elite fixture's ")
            .tempdir()
            .unwrap();
        let helper = directory.path().join("quoted ' helper");
        let fixture = br#"#!/bin/sh
[ "$(/usr/bin/stat -f %OLp "${0%/*}")" = 700 ] || exit 22
[ "$(/usr/bin/stat -f %OLp "$0")" = 700 ] || exit 23
printf '%s
' "$0" "$@"
"#;
        fs::write(&helper, fixture).unwrap();
        let digest = fixture_digest(fixture);
        verify_helper(&helper, &digest).unwrap();

        let result = run_fixture_verifier(
            &helper,
            &digest,
            "apply",
            &[r#"{"label":"контроллер ' A"}"#],
        );
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let text = String::from_utf8(result.stdout).unwrap();
        let mut lines = text.trim_end_matches(['\r', '\n']).lines();
        let staged = PathBuf::from(lines.next().unwrap());
        assert_ne!(staged, helper);
        assert!(staged.starts_with("/private/var/tmp"));
        assert_eq!(
            lines.collect::<Vec<_>>(),
            ["apply", r#"{"label":"контроллер ' A"}"#]
        );
        assert!(!staged.parent().unwrap().exists());

        // Replacing the original after the unprivileged check is rejected
        // by the verifier itself, before it creates an executable.
        fs::write(
            &helper,
            b"#!/bin/sh
printf 'ran modified fixture'
",
        )
        .unwrap();
        assert!(verify_helper(&helper, &digest).is_err());
        let result = run_fixture_verifier(&helper, &digest, "read", &[]);
        assert!(!result.status.success());
        assert!(!String::from_utf8_lossy(&result.stdout).contains("ran modified fixture"));
        assert!(String::from_utf8_lossy(&result.stderr).contains("checksum mismatch"));
    }

    #[test]
    fn authorization_rejects_a_symlink_even_if_its_target_matches() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = b"#!/bin/sh
printf 'unexpected execution'
";
        let path = directory.path().join("helper");
        let link = directory.path().join("linked-helper");
        fs::write(&path, fixture).unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let digest = fixture_digest(fixture);
        assert!(verify_helper(&link, &digest).is_err());
        let result = run_fixture_verifier(&link, &digest, "read", &[]);
        assert!(!result.status.success());
        assert!(!String::from_utf8_lossy(&result.stdout).contains("unexpected execution"));
    }
}
