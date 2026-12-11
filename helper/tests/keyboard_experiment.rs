#[path = "keyboard_experiment/model.rs"]
mod model;

use std::{
    cell::{Cell, RefCell},
    fs::{self, OpenOptions, TryLockError},
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    sync::{Condvar, Mutex, mpsc},
    thread,
    time::Duration,
};

use elite_profiles::{Edit, EditRequest, Snapshot, page_order, plan, plan_for_write};
use model::{
    Command, CompletionStatus, ConsumptionFault, Fault, Identity, MockControllers, MockDevice,
    MockTransport, PermitStore, PermitSyncStep, ProtocolPhase,
};

const NOW: u64 = 100;
const EXPIRES: u64 = 200;
const BOOTSTRAP: u64 = 1;
const RESTORE: u64 = 2;

fn identity() -> Identity {
    Identity {
        model: "mock-elite-series-2".into(),
        serial: "mock-01".into(),
        firmware: "mock-5.17".into(),
    }
}

fn request() -> EditRequest {
    EditRequest {
        slot: 3,
        snapshot: serde_json::from_str(include_str!(
            "../testdata/profiles-no-keyboard-reference.json"
        ))
        .unwrap(),
        edits: [
            ("P1", "key:9"),
            ("P2", "key:10"),
            ("P3", "key:8"),
            ("P4", "key:12"),
        ]
        .into_iter()
        .map(|(input, output)| Edit {
            input: input.into(),
            output: output.into(),
        })
        .collect(),
    }
}

fn set_byte(snapshot: &mut Snapshot, slot: usize, page: usize, offset: usize, value: u8) {
    let page = &mut snapshot[slot - 1].pages[page];
    let mut bytes = hex::decode(&page.hex).unwrap();
    bytes[offset] = value;
    page.hex = hex::encode(bytes);
}

struct Setup {
    directory: tempfile::TempDir,
    trusted_directory: tempfile::TempDir,
    hardware: MockControllers,
    store: PermitStore,
    request: EditRequest,
    expected: Snapshot,
    transport: MockTransport,
}

impl Setup {
    fn approved() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let trusted_directory = tempfile::tempdir().unwrap();
        let hardware = MockControllers::default();
        let store =
            PermitStore::create(directory.path(), trusted_directory.path(), hardware.clone())
                .unwrap();
        let request = request();
        let expected = plan(&request).unwrap().expected;
        store
            .register_device(&identity(), &request.snapshot)
            .unwrap();
        let transport = store.connect(&identity()).unwrap();
        store
            .approve_bootstrap(BOOTSTRAP, identity(), &request, &expected, EXPIRES)
            .unwrap();
        Self {
            directory,
            trusted_directory,
            hardware,
            store,
            transport,
            request,
            expected,
        }
    }

    fn reopen(self) -> Self {
        let Self {
            directory,
            trusted_directory,
            hardware,
            store,
            request,
            expected,
            transport: _,
        } = self;
        drop(store);
        let store = PermitStore::open(directory.path(), trusted_directory.path(), hardware.clone())
            .unwrap();
        let transport = store.connect(&identity()).unwrap();
        Self {
            directory,
            trusted_directory,
            hardware,
            store,
            transport,
            request,
            expected,
        }
    }

    fn run(&self) -> anyhow::Result<CompletionStatus> {
        self.transport
            .bootstrap(&self.store, BOOTSTRAP, &self.request, || NOW)
    }

    fn interrupt_bootstrap_after(&self, command: Command) -> Snapshot {
        self.transport.device().fault = Some(Fault::DisconnectAfter(command));
        assert!(self.run().is_err());
        let mut device = self.transport.device();
        assert_eq!(device.commands.last(), Some(&command));
        assert!(!device.readable);
        if matches!(command, Command::Write(_)) {
            restart_with_injected_readback(&mut device);
        } else {
            device.restart();
        }
        device.snapshot.clone()
    }

    fn approve_restore(&self, id: u64, observed: &Snapshot) {
        self.store
            .approve_restore(id, BOOTSTRAP, observed, EXPIRES)
            .unwrap();
    }
}

fn restart_with_injected_readback(device: &mut MockDevice) {
    // Keep a synthetic partial readback at Idle for tests of recovery byte scope.
    let partial = device.snapshot.clone();
    device.restart();
    device.snapshot = partial;
}

fn write_sequence() -> Vec<Command> {
    write_sequence_for(page_order(3))
}

fn write_sequence_for(pages: impl IntoIterator<Item = u8>) -> Vec<Command> {
    std::iter::once(Command::InitialCommit)
        .chain(pages.into_iter().map(Command::Write))
        .chain([Command::Init, Command::FinalCommit])
        .collect()
}

fn device_lock_path(store: &PermitStore) -> PathBuf {
    fs::read_dir(&store.path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "lock"))
        .unwrap()
}

#[test]
fn permit_binds_canonical_plan_and_cannot_be_reused_after_reopening_store() {
    let setup = Setup::approved();
    assert!(plan_for_write(&setup.request).is_err());
    let mut equivalent = setup.request.clone();
    equivalent.edits.reverse();
    setup
        .transport
        .bootstrap(&setup.store, BOOTSTRAP, &equivalent, || NOW)
        .unwrap();
    let setup = setup.reopen();
    let reopened = &setup.store;
    let replay = &setup.transport;
    assert!(
        replay
            .bootstrap(reopened, BOOTSTRAP, &setup.request, || NOW)
            .unwrap_err()
            .to_string()
            .contains("already used")
    );
    assert_eq!(replay.device().commands, write_sequence());
    assert_eq!(replay.device().snapshot, setup.expected);
    assert!(
        reopened
            .approve_restore(RESTORE, BOOTSTRAP, &setup.expected, EXPIRES)
            .is_err()
    );
}

#[test]
fn reopening_invalidates_outstanding_approvals_and_keeps_failed_issuance_reserved() {
    let setup = Setup::approved();
    let failed = 7;
    setup.store.fail_next_permit_sync(PermitSyncStep::Directory);
    let approve = |setup: &Setup, id| {
        setup
            .store
            .approve_bootstrap(id, identity(), &setup.request, &setup.expected, EXPIRES)
    };
    assert!(approve(&setup, failed).is_err());
    let setup = setup.reopen();
    assert!(
        setup
            .run()
            .unwrap_err()
            .to_string()
            .contains("fresh permit")
    );
    assert!(
        setup
            .transport
            .bootstrap(&setup.store, failed, &setup.request, || NOW)
            .unwrap_err()
            .to_string()
            .contains("issuance is not confirmed")
    );
    fs::remove_file(setup.store.path.join(format!("{failed:016x}.permit.json"))).unwrap();
    for id in [BOOTSTRAP, failed] {
        assert!(
            approve(&setup, id)
                .unwrap_err()
                .to_string()
                .contains("already reserved")
        );
        assert!(!setup.store.used_path(&identity(), id).unwrap().exists());
    }
    assert!(setup.transport.device().commands.is_empty());
    approve(&setup, 8).unwrap();
    setup
        .transport
        .bootstrap(&setup.store, 8, &setup.request, || NOW)
        .unwrap();
    assert_eq!(setup.transport.device().commands, write_sequence());
}

#[test]
fn reopening_reconciles_pending_consumption_with_no_working_use_record() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
    setup.approve_restore(RESTORE, &observed);
    setup
        .store
        .fail_next_consumption(ConsumptionFault::BeforeTransition);
    let error = setup
        .transport
        .restore(&setup.store, RESTORE, || NOW)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("injected failure before consumption transition")
    );
    let used = setup.store.used_path(&identity(), RESTORE).unwrap();
    let record = fs::read(&used).unwrap();
    fs::remove_file(&used).unwrap();

    let setup = setup.reopen();
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .unwrap_err()
            .to_string()
            .contains("fresh permit")
    );
    assert!(!used.exists());
    setup.approve_restore(3, &observed);
    assert_eq!(fs::read(&used).unwrap(), record);
    let before = [Command::InitialCommit, Command::Write(0x24)];
    assert_eq!(setup.transport.device().commands, before);
    setup.transport.restore(&setup.store, 3, || NOW).unwrap();
    let device = setup.transport.device();
    assert_eq!(&device.commands[before.len()..], write_sequence_for([0x24]));
    assert_eq!(device.snapshot, setup.request.snapshot);
    assert_eq!(device.committed_snapshot, setup.request.snapshot);
}

#[test]
fn reopening_cancels_unconfirmed_intent_and_keeps_the_mock_device_in_writing() {
    let setup = Setup::approved();
    setup.store.fail_intent_checkpoint_sync(0x2a);
    let error = setup.run().unwrap_err();
    assert!(error.to_string().contains("injected journal checkpoint"));
    let setup = setup.reopen();
    let before = [Command::InitialCommit, Command::Write(0x24)];
    let mut device = setup.transport.device();
    assert_eq!(device.commands, before);
    assert_eq!(device.protocol_phase, ProtocolPhase::Writing);
    let observed = device.snapshot.clone();
    drop(device);
    assert!(
        setup
            .store
            .approve_restore(RESTORE, BOOTSTRAP, &observed, EXPIRES)
            .unwrap_err()
            .to_string()
            .contains("not Idle")
    );
    assert!(
        !setup
            .store
            .used_path(&identity(), RESTORE)
            .unwrap()
            .exists()
    );
    device = setup.transport.device();
    restart_with_injected_readback(&mut device);
    drop(device);
    setup.approve_restore(RESTORE, &observed);
    setup
        .transport
        .restore(&setup.store, RESTORE, || NOW)
        .unwrap();
    let device = setup.transport.device();
    assert_eq!(&device.commands[before.len()..], write_sequence_for([0x24]));
    assert_eq!(device.committed_snapshot, setup.request.snapshot);
}

fn copy_mock_journal(source: &Path, destination: &Path) {
    fs::create_dir(destination).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_mock_journal(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn reopening_rejects_a_rollback_of_the_entire_working_journal() {
    let setup = Setup::approved();
    let work = setup.store.path.clone();
    let copies = tempfile::tempdir().unwrap();
    let earlier = copies.path().join("before-use");
    let current = copies.path().join("current");
    copy_mock_journal(&work, &earlier);
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
    fs::rename(&work, &current).unwrap();
    fs::rename(&earlier, &work).unwrap();

    let setup = setup.reopen();
    assert!(
        setup
            .run()
            .unwrap_err()
            .to_string()
            .contains("fresh permit")
    );
    let attempted =
        setup
            .store
            .approve_bootstrap(4, identity(), &setup.request, &setup.expected, EXPIRES);
    let recover = setup
        .store
        .approve_restore(RESTORE, BOOTSTRAP, &observed, EXPIRES);
    for operation in [attempted, recover] {
        assert!(
            operation
                .unwrap_err()
                .to_string()
                .contains("disagrees with the trusted head")
        );
    }
    let before = [Command::InitialCommit, Command::Write(0x24)];
    assert_eq!(setup.transport.device().commands, before);
    assert!(
        !setup
            .store
            .used_path(&identity(), BOOTSTRAP)
            .unwrap()
            .exists()
    );
    assert!(
        !setup
            .store
            .path
            .join("0000000000000004.permit.json")
            .exists()
    );

    fs::rename(&work, &earlier).unwrap();
    fs::rename(&current, &work).unwrap();
    setup.approve_restore(RESTORE, &observed);
    setup
        .transport
        .restore(&setup.store, RESTORE, || NOW)
        .unwrap();
    let device = setup.transport.device();
    assert_eq!(&device.commands[before.len()..], write_sequence_for([0x24]));
    assert_eq!(device.committed_snapshot, setup.request.snapshot);
}

#[test]
fn durable_authority_has_one_owner_and_cannot_be_recreated_from_working_files() {
    let setup = Setup::approved();
    let journal = setup.directory.path();
    let trusted = setup.trusted_directory.path();
    let open = || PermitStore::open(journal, trusted, setup.hardware.clone());
    assert!(open().err().unwrap().to_string().contains("already open"));
    let clone = setup.store.clone();
    drop(setup.store);
    assert!(open().err().unwrap().to_string().contains("already open"));
    drop(clone);
    let other_journal = tempfile::tempdir().unwrap();
    assert!(
        PermitStore::open(other_journal.path(), trusted, setup.hardware.clone())
            .err()
            .unwrap()
            .to_string()
            .contains("journal path differs")
    );
    drop(open().unwrap());
    fs::remove_file(trusted.join("authority.json")).unwrap();
    assert!(
        open()
            .err()
            .unwrap()
            .to_string()
            .contains("authority is missing")
    );
    assert!(
        PermitStore::create(journal, trusted, setup.hardware.clone())
            .err()
            .unwrap()
            .to_string()
            .contains("existing mock journal")
    );
    assert!(setup.transport.device().commands.is_empty());
}

#[test]
fn failed_trusted_publication_freezes_the_session_before_begin() {
    let setup = Setup::approved();
    let trusted = setup.trusted_directory.path().join("authority.json");
    let saved = trusted.with_extension("saved");
    fs::rename(&trusted, &saved).unwrap();
    fs::create_dir(&trusted).unwrap();
    let error = setup.run().unwrap_err();
    assert!(
        error
            .to_string()
            .contains("cannot publish trusted mock authority")
    );
    assert!(
        !setup
            .store
            .used_path(&identity(), BOOTSTRAP)
            .unwrap()
            .exists()
    );
    fs::remove_dir(&trusted).unwrap();
    fs::rename(&saved, &trusted).unwrap();
    assert!(
        setup
            .run()
            .unwrap_err()
            .to_string()
            .contains("requires reopening")
    );
    assert!(setup.transport.device().commands.is_empty());

    let setup = setup.reopen();
    assert!(
        setup
            .run()
            .unwrap_err()
            .to_string()
            .contains("fresh permit")
    );
    setup
        .store
        .approve_bootstrap(8, identity(), &setup.request, &setup.expected, EXPIRES)
        .unwrap();
    setup
        .transport
        .bootstrap(&setup.store, 8, &setup.request, || NOW)
        .unwrap();
    assert_eq!(setup.transport.device().commands, write_sequence());
}

#[test]
fn reopening_the_store_does_not_clear_an_unknown_control_outcome() {
    let setup = Setup::approved();
    setup.transport.device().fault = Some(Fault::DisconnectBeforeApply(Command::InitialCommit));
    assert!(
        setup
            .run()
            .unwrap_err()
            .to_string()
            .contains("outcome is unknown")
    );
    let setup = setup.reopen();
    assert_eq!(setup.transport.device().protocol_phase, ProtocolPhase::Idle);
    let approve = || {
        setup
            .store
            .approve_bootstrap(8, identity(), &setup.request, &setup.expected, EXPIRES)
    };
    assert!(
        approve()
            .unwrap_err()
            .to_string()
            .contains("outcome is unknown")
    );
    assert_eq!(setup.transport.device().commands, [Command::InitialCommit]);
    setup.transport.device().restart();
    approve().unwrap();
    setup
        .transport
        .bootstrap(&setup.store, 8, &setup.request, || NOW)
        .unwrap();
    assert_eq!(&setup.transport.device().commands[1..], write_sequence());
}

#[test]
fn missing_expired_or_mismatched_approval_sends_no_commands() {
    let setup = Setup::approved();
    let mut wrong_slot = setup.request.clone();
    wrong_slot.slot = 2;
    let mut wrong_assignments = setup.request.clone();
    wrong_assignments.edits[0].output = "key:1".into();
    let mut wrong_source = setup.request.clone();
    set_byte(&mut wrong_source.snapshot, 1, 2, 1, 0x21);
    for (id, request, now, message) in [
        (99, &setup.request, NOW, "no readable approval"),
        (BOOTSTRAP, &setup.request, EXPIRES, "expired"),
        (BOOTSTRAP, &wrong_slot, NOW, "slot or assignments"),
        (BOOTSTRAP, &wrong_assignments, NOW, "slot or assignments"),
        (BOOTSTRAP, &wrong_source, NOW, "request source"),
    ] {
        let error = setup
            .transport
            .bootstrap(&setup.store, id, request, || now)
            .unwrap_err();
        assert!(error.to_string().contains(message), "{error:#}");
        let device = setup.transport.device();
        assert!(device.commands.is_empty());
        assert_eq!(device.snapshot, setup.request.snapshot);
    }
    // Preflight failures above leave the legitimate approval available.
    setup.run().unwrap();
}

#[test]
fn live_identity_firmware_or_snapshot_changes_stop_before_begin() {
    let setup = Setup::approved();
    for other in [
        Identity {
            model: "another model".into(),
            ..identity()
        },
        Identity {
            serial: "another serial".into(),
            ..identity()
        },
        Identity {
            firmware: "another firmware".into(),
            ..identity()
        },
    ] {
        let transport = setup.store.connect(&identity()).unwrap();
        transport.device().identity = other;
        assert!(
            transport
                .bootstrap(&setup.store, BOOTSTRAP, &setup.request, || NOW)
                .unwrap_err()
                .to_string()
                .contains("identity or firmware")
        );
        assert!(transport.device().commands.is_empty());
        transport.device().identity = identity();
    }
    {
        let mut live = setup.transport.device();
        set_byte(&mut live.snapshot, 2, 2, 1, 0x22);
    }
    assert!(setup.run().unwrap_err().to_string().contains("live source"));
    assert!(setup.transport.device().commands.is_empty());
}

#[test]
fn approval_requires_the_exact_expected_bytes_and_a_serial_number() {
    let setup = Setup::approved();
    let mut wrong_expected = setup.expected.clone();
    set_byte(&mut wrong_expected, 3, 0, 1, 0x3a);
    let error = setup
        .store
        .approve_bootstrap(9, identity(), &setup.request, &wrong_expected, EXPIRES)
        .unwrap_err();
    assert!(error.to_string().contains("approved output"));
    let error = setup
        .store
        .approve_bootstrap(
            9,
            Identity {
                serial: String::new(),
                ..identity()
            },
            &setup.request,
            &setup.expected,
            EXPIRES,
        )
        .unwrap_err();
    assert!(error.to_string().contains("serial"));
    assert!(setup.transport.device().commands.is_empty());
}

#[test]
fn altered_expected_hash_does_not_match_trusted_issuance() {
    let setup = Setup::approved();
    let path = setup.store.path.join("0000000000000001.permit.json");
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let first = &mut record["expected"][0];
    *first = (first.as_u64().unwrap() ^ 1).into();
    fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    assert!(
        setup
            .run()
            .unwrap_err()
            .to_string()
            .contains("permit file differs from the issued approval")
    );
    assert!(setup.transport.device().commands.is_empty());
    assert!(
        !setup
            .store
            .used_path(&identity(), BOOTSTRAP)
            .unwrap()
            .exists()
    );
}

#[test]
fn bootstrap_permit_with_a_failed_file_sync_cannot_be_executed_or_reissued() {
    let setup = Setup::approved();
    let failed_id = 9;
    let path = setup.store.path.join("0000000000000009.permit.json");
    let issue = || {
        setup.store.approve_bootstrap(
            failed_id,
            identity(),
            &setup.request,
            &setup.expected,
            EXPIRES,
        )
    };
    setup.store.fail_next_permit_sync(PermitSyncStep::File);
    assert!(
        issue()
            .unwrap_err()
            .to_string()
            .contains("permit file sync failure")
    );
    let record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(record["expires_at"], EXPIRES);
    assert_eq!(record["slot"], 3);

    let reopened = setup.store.clone();
    let session = reopened.connect(&identity()).unwrap();
    let error = session
        .bootstrap(&reopened, failed_id, &setup.request, || NOW)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("permit issuance is not confirmed")
    );
    assert!(!reopened.used_path(&identity(), failed_id).unwrap().exists());
    assert!(session.device().commands.is_empty());
    assert_eq!(session.device().committed_snapshot, setup.request.snapshot);

    fs::remove_file(&path).unwrap();
    assert!(
        issue()
            .unwrap_err()
            .to_string()
            .contains("permit ID already reserved")
    );
    assert!(!path.exists());
    setup.run().unwrap();
    assert_eq!(session.device().commands, write_sequence());
}

#[test]
fn recovery_permit_with_a_failed_directory_sync_cannot_be_executed() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::FinalCommit);
    setup.store.fail_next_permit_sync(PermitSyncStep::Directory);
    let error = setup
        .store
        .approve_restore(RESTORE, BOOTSTRAP, &observed, EXPIRES)
        .unwrap_err();
    assert!(error.to_string().contains("permit directory sync failure"));
    let record: serde_json::Value = serde_json::from_slice(
        &fs::read(setup.store.path.join("0000000000000002.permit.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(record["action"]["Restore"]["attempt"], BOOTSTRAP);

    let reopened = setup.store.clone();
    let session = reopened.connect(&identity()).unwrap();
    let error = session.restore(&reopened, RESTORE, || NOW).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("permit issuance is not confirmed")
    );
    assert!(!reopened.used_path(&identity(), RESTORE).unwrap().exists());
    assert!(
        !reopened
            .path
            .join("0000000000000001.complete.json")
            .exists()
    );
    assert_eq!(session.device().commands, write_sequence());
    assert_eq!(session.device().committed_snapshot, observed);

    reopened
        .approve_restore(3, BOOTSTRAP, &observed, EXPIRES)
        .unwrap();
    session.restore(&reopened, 3, || NOW).unwrap();
    assert_eq!(session.device().committed_snapshot, setup.request.snapshot);
}

#[test]
fn expiry_during_preflight_or_persistence_sends_no_commands() {
    for (ticks, consumed) in [
        ([NOW, EXPIRES, EXPIRES], false),
        ([NOW, NOW, EXPIRES], true),
    ] {
        let setup = Setup::approved();
        let call = Cell::new(0);
        let now = || ticks[call.replace(call.get() + 1)];
        let error = setup
            .transport
            .bootstrap(&setup.store, BOOTSTRAP, &setup.request, now)
            .unwrap_err();
        assert!(error.to_string().contains("expired"));
        assert!(setup.transport.device().commands.is_empty());
        assert_eq!(
            setup
                .store
                .used_path(&identity(), BOOTSTRAP)
                .unwrap()
                .is_file(),
            consumed
        );
    }
}

#[test]
fn concurrent_claim_from_two_store_instances_has_one_winner() {
    let setup = Setup::approved();
    let first = setup.store.connect(&identity()).unwrap();
    let second = setup.store.connect(&identity()).unwrap();
    let arrivals = Mutex::new(0);
    let ready = Condvar::new();
    let request = &setup.request;
    let run = |transport: &MockTransport| {
        let reopened = setup.store.clone();
        let checks = Cell::new(0);
        transport.bootstrap(&reopened, BOOTSTRAP, request, || {
            if checks.replace(checks.get() + 1) == 0 {
                // Let both calls enter before either acquires the controller lock.
                let mut count = arrivals.lock().unwrap();
                *count += 1;
                ready.notify_all();
                let (count, _) = ready
                    .wait_timeout_while(count, Duration::from_secs(5), |count| *count < 2)
                    .unwrap();
                assert_eq!(*count, 2, "both sessions must enter");
            }
            NOW
        })
    };
    let (first_result, second_result) = thread::scope(|scope| {
        let first = scope.spawn(|| run(&first));
        let second = scope.spawn(|| run(&second));
        (first.join().unwrap(), second.join().unwrap())
    });
    assert_ne!(first_result.is_ok(), second_result.is_ok());
    let error = first_result.and(second_result).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("already used") || message.contains("stale approval"));
    assert_eq!(first.device().commands, write_sequence());
    assert_eq!(second.device().snapshot, setup.expected);
}

#[test]
fn lost_first_commit_reply_consumes_approval_without_retry_or_restoring_unchanged_bytes() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::InitialCommit);
    assert_eq!(observed, setup.request.snapshot);
    assert!(
        setup
            .run()
            .unwrap_err()
            .to_string()
            .contains("already used")
    );
    let error = setup
        .store
        .approve_restore(RESTORE, BOOTSTRAP, &observed, EXPIRES)
        .unwrap_err();
    assert!(error.to_string().contains("no page write intent"));
    assert_eq!(setup.transport.device().commands, [Command::InitialCommit]);
}

fn control_reply_loss_cases() -> [(Command, bool, ProtocolPhase); 6] {
    [
        (Command::InitialCommit, false, ProtocolPhase::Idle),
        (Command::InitialCommit, true, ProtocolPhase::Writing),
        (Command::Init, false, ProtocolPhase::Writing),
        (Command::Init, true, ProtocolPhase::ReadyToCommit),
        (Command::FinalCommit, false, ProtocolPhase::ReadyToCommit),
        (Command::FinalCommit, true, ProtocolPhase::Idle),
    ]
}

fn lost_control_reply(command: Command, applied: bool) -> Fault {
    if applied {
        Fault::DisconnectAfter(command)
    } else {
        Fault::DisconnectBeforeApply(command)
    }
}

#[test]
fn bootstrap_control_reply_loss_stops_and_requires_restart_and_fresh_approval() {
    let sequence = write_sequence();
    for (command, applied, phase) in control_reply_loss_cases() {
        let setup = Setup::approved();
        setup.transport.device().fault = Some(lost_control_reply(command, applied));
        let error = setup.run().unwrap_err();
        let diagnostic =
            format!("mock {command:?} outcome is unknown; restart and reread before proceeding");
        assert_eq!(error.to_string(), diagnostic);
        let stop = sequence.iter().position(|entry| *entry == command).unwrap();
        let prefix = &sequence[..=stop];
        let before_first_write = command == Command::InitialCommit;
        let commit_applied = command == Command::FinalCommit && applied;
        let store = setup.store.clone();
        let session = store.connect(&identity()).unwrap();
        {
            let mut device = session.device();
            assert_eq!(device.commands, prefix);
            assert_eq!(device.protocol_phase, phase);
            assert!(!device.readable);
            assert_eq!(
                &device.snapshot,
                if before_first_write {
                    &setup.request.snapshot
                } else {
                    &setup.expected
                }
            );
            assert_eq!(
                &device.committed_snapshot,
                if commit_applied {
                    &setup.expected
                } else {
                    &setup.request.snapshot
                }
            );
            device.readable = true; // Reconnecting alone cannot clear the unknown outcome.
        }
        assert!(store.used_path(&identity(), BOOTSTRAP).unwrap().is_file());
        assert!(!store.path.join("0000000000000001.complete.json").exists());
        assert!(
            session
                .bootstrap(&store, BOOTSTRAP, &setup.request, || NOW)
                .unwrap_err()
                .to_string()
                .contains("already used")
        );
        let fresh = 3;
        let blocked = if before_first_write {
            store.approve_bootstrap(fresh, identity(), &setup.request, &setup.expected, EXPIRES)
        } else {
            store.approve_restore(fresh, BOOTSTRAP, &setup.expected, EXPIRES)
        };
        assert_eq!(blocked.unwrap_err().to_string(), diagnostic);
        assert!(!store.path.join("0000000000000003.permit.json").exists());
        assert_eq!(session.device().commands, prefix);

        session.device().restart();
        let observed = session.device().snapshot.clone();
        assert_eq!(
            &observed,
            if commit_applied {
                &setup.expected
            } else {
                &setup.request.snapshot
            }
        );
        let (status, expected, suffix) = if before_first_write {
            let error = store
                .approve_restore(RESTORE, BOOTSTRAP, &observed, EXPIRES)
                .unwrap_err();
            assert!(error.to_string().contains("no page write intent"));
            store
                .approve_bootstrap(fresh, identity(), &setup.request, &setup.expected, EXPIRES)
                .unwrap();
            (
                session
                    .bootstrap(&store, fresh, &setup.request, || NOW)
                    .unwrap(),
                &setup.expected,
                sequence.as_slice(),
            )
        } else {
            store
                .approve_restore(fresh, BOOTSTRAP, &observed, EXPIRES)
                .unwrap();
            (
                session.restore(&store, fresh, || NOW).unwrap(),
                &setup.request.snapshot,
                if commit_applied {
                    sequence.as_slice()
                } else {
                    &[]
                },
            )
        };
        assert!(matches!(status, CompletionStatus::Verified));
        let device = session.device();
        assert_eq!(&device.commands[prefix.len()..], suffix);
        assert_eq!(&device.snapshot, expected);
        assert_eq!(&device.committed_snapshot, expected);
        assert_eq!(device.protocol_phase, ProtocolPhase::Idle);
    }
}

#[test]
fn restore_control_reply_loss_consumes_approval_and_recovers_saved_state_after_restart() {
    let sequence = write_sequence();
    for (command, applied, phase) in control_reply_loss_cases() {
        let setup = Setup::approved();
        let original = &setup.request.snapshot;
        let changed = setup.interrupt_bootstrap_after(Command::FinalCommit);
        setup.approve_restore(RESTORE, &changed);
        setup.approve_restore(3, &changed);
        setup.transport.device().fault = Some(lost_control_reply(command, applied));
        let store = setup.store.clone();
        let session = store.connect(&identity()).unwrap();
        let diagnostic =
            format!("mock {command:?} outcome is unknown; restart and reread before proceeding");
        let error = session.restore(&store, RESTORE, || NOW).unwrap_err();
        assert_eq!(error.to_string(), diagnostic);
        let stop = sequence.iter().position(|entry| *entry == command).unwrap();
        let failed = [sequence.as_slice(), &sequence[..=stop]].concat();
        let commit_applied = command == Command::FinalCommit && applied;
        let visible = if command == Command::InitialCommit {
            &changed
        } else {
            original
        };
        let saved = if commit_applied { original } else { &changed };
        {
            let mut device = session.device();
            assert_eq!(device.commands, failed);
            assert_eq!(device.protocol_phase, phase);
            assert!(!device.readable);
            assert_eq!(&device.snapshot, visible);
            assert_eq!(&device.committed_snapshot, saved);
            device.readable = true;
        }
        assert!(store.used_path(&identity(), RESTORE).unwrap().is_file());
        assert!(!store.path.join("0000000000000001.complete.json").exists());
        assert!(
            session
                .restore(&store, RESTORE, || NOW)
                .unwrap_err()
                .to_string()
                .contains("already used")
        );
        assert!(
            session
                .restore(&store, 3, || NOW)
                .unwrap_err()
                .to_string()
                .contains("stale approval")
        );
        assert!(!store.used_path(&identity(), 3).unwrap().exists());
        assert_eq!(
            store
                .approve_restore(4, BOOTSTRAP, visible, EXPIRES)
                .unwrap_err()
                .to_string(),
            diagnostic
        );
        assert!(!store.path.join("0000000000000004.permit.json").exists());
        assert_eq!(session.device().commands, failed);

        session.device().restart();
        assert_eq!(&session.device().snapshot, saved);
        store.approve_restore(4, BOOTSTRAP, saved, EXPIRES).unwrap();
        let status = session.restore(&store, 4, || NOW).unwrap();
        assert!(matches!(status, CompletionStatus::Verified));
        let device = session.device();
        assert_eq!(
            &device.commands[failed.len()..],
            if commit_applied {
                &[]
            } else {
                sequence.as_slice()
            }
        );
        assert_eq!(&device.snapshot, original);
        assert_eq!(&device.committed_snapshot, original);
        assert_eq!(device.protocol_phase, ProtocolPhase::Idle);
        assert!(store.path.join("0000000000000001.complete.json").is_file());
    }
}

#[test]
fn interrupted_restore_write_cannot_close_without_confirmed_idle() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
    setup.approve_restore(RESTORE, &observed);
    setup.transport.device().fault = Some(Fault::DisconnectAfter(Command::Write(0x24)));
    let error = setup
        .transport
        .restore(&setup.store, RESTORE, || NOW)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("mock connection lost after Write")
    );

    let original = &setup.request.snapshot;
    let marker = setup.store.path.join("0000000000000001.complete.json");
    let checkpoint = device_lock_path(&setup.store).with_extension("json");
    let before = fs::read(&checkpoint).unwrap();
    let commands = {
        let mut device = setup.transport.device();
        assert_eq!(device.protocol_phase, ProtocolPhase::Writing);
        assert_eq!(&device.snapshot, original);
        assert_eq!(&device.committed_snapshot, original);
        device.readable = true; // Reconnection alone leaves the transaction open.
        device.commands.clone()
    };
    let store = setup.store.clone();
    let session = store.connect(&identity()).unwrap();
    let error = store
        .approve_restore(3, BOOTSTRAP, original, EXPIRES)
        .unwrap_err();
    assert!(error.to_string().contains("mock protocol is not Idle"));
    assert!(!store.path.join("0000000000000003.permit.json").exists());
    assert!(!marker.exists());
    assert_eq!(fs::read(&checkpoint).unwrap(), before);
    assert_eq!(session.device().commands, commands);

    session.device().restart();
    store
        .approve_restore(3, BOOTSTRAP, original, EXPIRES)
        .unwrap();
    // A permit cannot stand in for observing Idle in the execution session.
    session.device().protocol_phase = ProtocolPhase::Writing;
    let error = session.restore(&store, 3, || NOW).unwrap_err();
    assert!(error.to_string().contains("mock protocol is not Idle"));
    assert!(!store.used_path(&identity(), 3).unwrap().exists());
    assert!(!marker.exists());
    assert_eq!(fs::read(&checkpoint).unwrap(), before);
    assert_eq!(session.device().commands, commands);

    session.device().restart();
    store
        .approve_restore(4, BOOTSTRAP, original, EXPIRES)
        .unwrap();
    assert!(matches!(
        session.restore(&store, 4, || NOW).unwrap(),
        CompletionStatus::Verified
    ));
    assert!(marker.is_file());
    assert_eq!(session.device().commands, commands);
    assert_eq!(session.device().protocol_phase, ProtocolPhase::Idle);
    assert!(
        session
            .restore(&store, RESTORE, || NOW)
            .unwrap_err()
            .to_string()
            .contains("already used")
    );
}

#[test]
fn first_write_intent_failure_blocks_new_initial_commit_until_idle() {
    let setup = Setup::approved();
    setup.store.fail_intent_checkpoint_sync(0x24);
    let error = setup.run().unwrap_err();
    assert!(
        error
            .to_string()
            .contains("injected journal checkpoint directory sync failure")
    );
    {
        let device = setup.transport.device();
        assert_eq!(device.commands, [Command::InitialCommit]);
        assert_eq!(device.protocol_phase, ProtocolPhase::Writing);
        assert_eq!(device.snapshot, setup.request.snapshot);
        assert_eq!(device.committed_snapshot, setup.request.snapshot);
    }
    let store = setup.store.clone();
    let session = store.connect(&identity()).unwrap();
    let approve =
        |id| store.approve_bootstrap(id, identity(), &setup.request, &setup.expected, EXPIRES);
    // Journal reconciliation cancels the unexecuted intent and leaves the protocol open.
    let error = approve(3).unwrap_err();
    assert!(error.to_string().contains("mock protocol is not Idle"));
    assert!(!store.path.join("0000000000000003.permit.json").exists());
    assert_eq!(session.device().commands, [Command::InitialCommit]);

    session.device().restart();
    approve(3).unwrap();
    // Inject an open transaction at execution with the approved bytes still intact.
    session.device().protocol_phase = ProtocolPhase::Writing;
    let error = session
        .bootstrap(&store, 3, &setup.request, || NOW)
        .unwrap_err();
    assert!(error.to_string().contains("mock protocol is not Idle"));
    assert!(!store.used_path(&identity(), 3).unwrap().exists());
    assert_eq!(session.device().commands, [Command::InitialCommit]);

    session.device().restart();
    approve(4).unwrap();
    assert!(matches!(
        session
            .bootstrap(&store, 4, &setup.request, || NOW)
            .unwrap(),
        CompletionStatus::Verified
    ));
    let device = session.device();
    assert_eq!(&device.commands[1..], write_sequence());
    assert_eq!(device.committed_snapshot, setup.expected);
    assert_eq!(device.protocol_phase, ProtocolPhase::Idle);
}

#[test]
fn concurrent_recoveries_with_distinct_permits_share_the_controller_lock() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
    setup.approve_restore(RESTORE, &observed);
    setup.approve_restore(3, &observed);
    let first = setup.store.connect(&identity()).unwrap();
    let second = setup.store.connect(&identity()).unwrap();
    let (paused_tx, paused_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let (entered_tx, entered_rx) = mpsc::channel();
    let timeout = Duration::from_secs(5);
    let first_store = setup.store.clone();
    let second_store = setup.store.clone();
    thread::scope(|scope| {
        let first = &first;
        let winner = scope.spawn(move || {
            let calls = Cell::new(0);
            first.restore(&first_store, RESTORE, || {
                if calls.replace(calls.get() + 1) == 1 {
                    // Source and permit checked, generation not yet advanced.
                    paused_tx.send(()).unwrap();
                    resume_rx.recv_timeout(timeout).unwrap();
                }
                NOW
            })
        });
        paused_rx.recv_timeout(timeout).unwrap();
        let lock_path = device_lock_path(&setup.store);
        let other_handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock_path)
            .unwrap();
        assert!(matches!(
            other_handle.try_lock(),
            Err(TryLockError::WouldBlock)
        ));

        let second = &second;
        let loser = scope.spawn(move || {
            let entered = Cell::new(false);
            second.restore(&second_store, 3, || {
                if !entered.replace(true) {
                    entered_tx.send(()).unwrap();
                }
                NOW
            })
        });
        entered_rx.recv_timeout(timeout).unwrap();
        resume_tx.send(()).unwrap();
        winner.join().unwrap().unwrap();
        let error = loser.join().unwrap().unwrap_err();
        assert!(error.to_string().contains("stale approval"));
    });

    assert_eq!(
        first.device().commands,
        [
            [Command::InitialCommit, Command::Write(0x24)].as_slice(),
            &write_sequence_for([0x24])
        ]
        .concat()
    );
    assert_eq!(second.device().snapshot, setup.request.snapshot);
    assert!(!setup.store.used_path(&identity(), 3).unwrap().exists());
}

#[test]
fn replacing_the_lock_file_cannot_consume_two_recoveries_in_one_generation() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
    setup.approve_restore(RESTORE, &observed);
    setup.approve_restore(3, &observed);
    let reopened = setup.store.clone();
    let second = reopened.connect(&identity()).unwrap();
    let lock_path = device_lock_path(&setup.store);
    let (paused_tx, paused_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let (entered_tx, entered_rx) = mpsc::channel();
    let timeout = Duration::from_secs(5);

    thread::scope(|scope| {
        let first_session = &setup.transport;
        let original_store = &setup.store;
        let first = scope.spawn(move || {
            let calls = Cell::new(0);
            first_session.restore(original_store, RESTORE, || {
                match calls.replace(calls.get() + 1) {
                    0 => NOW,
                    1 => {
                        paused_tx.send(()).unwrap();
                        resume_rx.recv_timeout(timeout).unwrap();
                        NOW
                    }
                    _ => EXPIRES,
                }
            })
        });
        paused_rx.recv_timeout(timeout).unwrap();
        fs::rename(&lock_path, lock_path.with_extension("retired")).unwrap();
        let replacement = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .unwrap();
        // The replacement is a free file lock. The original operation still
        // holds the shared registration lock that protects consumption.
        replacement.try_lock().unwrap();
        replacement.unlock().unwrap();
        assert!(second.registration_busy());

        let second = &second;
        let reopened = &reopened;
        let contender = scope.spawn(move || {
            let entered = Cell::new(false);
            second.restore(reopened, 3, || {
                if !entered.replace(true) {
                    entered_tx.send(()).unwrap();
                }
                NOW
            })
        });
        entered_rx.recv_timeout(timeout).unwrap();
        resume_tx.send(()).unwrap();
        let error = first.join().unwrap().unwrap_err();
        assert!(error.to_string().contains("expired before mock write"));
        let error = contender.join().unwrap().unwrap_err();
        assert!(error.to_string().contains("stale approval"));
    });

    let used: serde_json::Value = serde_json::from_slice(
        &fs::read(reopened.used_path(&identity(), RESTORE).unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(used["generation"], 2);
    assert!(!reopened.used_path(&identity(), 3).unwrap().exists());
    assert_eq!(
        second.device().commands,
        [Command::InitialCommit, Command::Write(0x24)]
    );
    assert_eq!(second.device().snapshot, observed);

    reopened
        .approve_restore(4, BOOTSTRAP, &observed, EXPIRES)
        .unwrap();
    second.restore(&reopened, 4, || NOW).unwrap();
    assert_eq!(second.device().committed_snapshot, setup.request.snapshot);
}

#[test]
fn interrupted_consumption_preserves_recovery_and_requires_a_fresh_permit() {
    for fault in [
        ConsumptionFault::UsedDirectorySync,
        ConsumptionFault::BeforeTransition,
        ConsumptionFault::BeforeCheckpoint,
        ConsumptionFault::CheckpointDirectorySync,
    ] {
        let setup = Setup::approved();
        let observed = setup.interrupt_bootstrap_after(Command::Write(0x2a));
        let commands = setup.transport.device().commands.clone();
        setup.approve_restore(RESTORE, &observed);
        setup.approve_restore(3, &observed);
        let bootstrap_used = setup.store.used_path(&identity(), BOOTSTRAP).unwrap();
        let original_backup = fs::read(&bootstrap_used).unwrap();
        let checkpoint = device_lock_path(&setup.store).with_extension("json");
        let before: serde_json::Value =
            serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
        let revision = before["revision"].as_u64().unwrap();

        setup.store.fail_next_consumption(fault);
        let error = setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .unwrap_err();
        assert!(
            error.to_string().contains("injected"),
            "{fault:?}: {error:#}"
        );
        assert_eq!(setup.transport.device().commands, commands);
        assert_eq!(setup.transport.device().snapshot, observed);
        let consumed_file = setup.store.used_path(&identity(), RESTORE).unwrap();
        let used: serde_json::Value =
            serde_json::from_slice(&fs::read(&consumed_file).unwrap()).unwrap();
        assert_eq!(used["generation"], 2);
        let disk: serde_json::Value =
            serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
        let checkpoint_replaced = fault == ConsumptionFault::CheckpointDirectorySync;
        assert_eq!(disk["generation"], if checkpoint_replaced { 2 } else { 1 });
        assert_eq!(disk["attempt"], before["attempt"]);
        let transition = checkpoint
            .with_extension("transitions")
            .join(format!("{:016x}.json", revision + 1));
        assert_eq!(
            transition.exists(),
            matches!(
                fault,
                ConsumptionFault::BeforeCheckpoint | ConsumptionFault::CheckpointDirectorySync
            )
        );

        let reopened = setup.store.clone();
        let session = reopened.connect(&identity()).unwrap();
        assert!(
            session
                .restore(&reopened, RESTORE, || NOW)
                .unwrap_err()
                .to_string()
                .contains("already used")
        );
        reopened
            .approve_restore(4, BOOTSTRAP, &observed, EXPIRES)
            .unwrap();
        assert!(
            session
                .restore(&reopened, 3, || NOW)
                .unwrap_err()
                .to_string()
                .contains("stale approval")
        );
        assert!(!reopened.used_path(&identity(), 3).unwrap().exists());
        let reconciled: serde_json::Value =
            serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
        assert_eq!(reconciled["generation"], 2);
        assert_eq!(reconciled["revision"], revision + 1);
        assert_eq!(reconciled["attempt"], before["attempt"]);
        assert_eq!(fs::read(&bootstrap_used).unwrap(), original_backup);
        assert_eq!(session.device().commands, commands);
        session.restore(&reopened, 4, || NOW).unwrap();
        let device = session.device();
        assert_eq!(
            &device.commands[commands.len()..],
            write_sequence_for([0x24, 0x2a])
        );
        assert_eq!(device.snapshot, setup.request.snapshot);
        assert_eq!(device.committed_snapshot, setup.request.snapshot);
    }
}

#[test]
fn losing_the_pending_use_file_cannot_revalidate_the_old_permit() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
    setup.approve_restore(RESTORE, &observed);
    setup
        .store
        .fail_next_consumption(ConsumptionFault::BeforeTransition);
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .is_err()
    );
    let used_path = setup.store.used_path(&identity(), RESTORE).unwrap();
    let used_before = fs::read(&used_path).unwrap();
    fs::remove_file(&used_path).unwrap();

    let reopened = setup.store.clone();
    let session = reopened.connect(&identity()).unwrap();
    let error = session.restore(&reopened, RESTORE, || NOW).unwrap_err();
    assert!(error.to_string().contains("stale approval"));
    assert_eq!(fs::read(&used_path).unwrap(), used_before);
    assert_eq!(
        session.device().commands,
        [Command::InitialCommit, Command::Write(0x24)]
    );
    reopened
        .approve_restore(3, BOOTSTRAP, &observed, EXPIRES)
        .unwrap();
    session.restore(&reopened, 3, || NOW).unwrap();
    assert_eq!(session.device().committed_snapshot, setup.request.snapshot);
}

#[test]
fn reconciliation_stops_if_the_pending_use_file_conflicts_with_the_reservation() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
    setup.approve_restore(RESTORE, &observed);
    setup
        .store
        .fail_next_consumption(ConsumptionFault::BeforeTransition);
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .is_err()
    );
    let used = setup.store.used_path(&identity(), RESTORE).unwrap();
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&used).unwrap()).unwrap();
    record["backup"] = serde_json::to_value(&setup.request.snapshot).unwrap();
    fs::write(&used, serde_json::to_vec(&record).unwrap()).unwrap();
    let checkpoint = device_lock_path(&setup.store).with_extension("json");
    let before = fs::read(&checkpoint).unwrap();

    let reopened = setup.store.clone();
    let error = reopened
        .approve_restore(3, BOOTSTRAP, &observed, EXPIRES)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("record differs from the trusted consumption")
    );
    assert_eq!(fs::read(&checkpoint).unwrap(), before);
    assert!(!reopened.path.join("0000000000000003.permit.json").exists());
    assert_eq!(
        setup.transport.device().commands,
        [Command::InitialCommit, Command::Write(0x24)]
    );
}

#[test]
fn a_failed_second_write_intent_can_be_canceled_without_authorizing_that_page() {
    for checkpoint_published in [false, true] {
        let setup = Setup::approved();
        let checkpoint = device_lock_path(&setup.store).with_extension("json");
        let transitions = checkpoint.with_extension("transitions");
        let blocked = RefCell::new(None);
        let clock = Cell::new(0);
        if checkpoint_published {
            setup.store.fail_intent_checkpoint_sync(0x2a);
        }
        let error = setup
            .transport
            .bootstrap(&setup.store, BOOTSTRAP, &setup.request, || {
                if clock.replace(clock.get() + 1) == 2 && !checkpoint_published {
                    let reserved: serde_json::Value =
                        serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
                    let second = reserved["revision"].as_u64().unwrap() + 2;
                    let path = transitions.join(format!("{second:016x}.json"));
                    fs::create_dir(&path).unwrap();
                    blocked.replace(Some(path));
                }
                NOW
            })
            .unwrap_err();
        let message = if checkpoint_published {
            "injected journal checkpoint directory sync failure"
        } else {
            "invalid reserved record"
        };
        assert!(error.to_string().contains(message), "{error:#}");
        let commands = [Command::InitialCommit, Command::Write(0x24)];
        let observed = {
            let device = setup.transport.device();
            assert_eq!(device.commands, commands);
            assert_ne!(device.snapshot, setup.request.snapshot);
            assert_eq!(device.committed_snapshot, setup.request.snapshot);
            device.snapshot.clone()
        };
        let on_disk: serde_json::Value =
            serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
        assert_eq!(
            on_disk["attempt"]["attempted_pages"],
            if checkpoint_published {
                serde_json::json!([0x24, 0x2a])
            } else {
                serde_json::json!([0x24])
            }
        );
        if let Some(path) = blocked.into_inner() {
            fs::remove_dir(path).unwrap();
        }

        let reopened = setup.store.clone();
        let session = reopened.connect(&identity()).unwrap();
        restart_with_injected_readback(&mut session.device());
        let mut drift = observed.clone();
        drift[2].pages[1] = setup.expected[2].pages[1].clone();
        assert_ne!(drift, observed);
        session.device().snapshot = drift.clone();
        let error = reopened
            .approve_restore(RESTORE, BOOTSTRAP, &drift, EXPIRES)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("page 2a differs outside the bootstrap write intents"),
            "{error:#}"
        );
        let reconciled: serde_json::Value =
            serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
        let final_revision =
            on_disk["revision"].as_u64().unwrap() + u64::from(!checkpoint_published);
        assert_eq!(reconciled["revision"], final_revision);
        let transition: serde_json::Value = serde_json::from_slice(
            &fs::read(transitions.join(format!("{final_revision:016x}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(transition, reconciled);
        assert_eq!(reconciled["generation"], on_disk["generation"]);
        assert_eq!(
            reconciled["attempt"]["attempted_pages"],
            serde_json::json!([0x24])
        );
        assert_eq!(session.device().commands, commands);
        assert!(!reopened.path.join("0000000000000002.permit.json").exists());
        assert!(
            setup
                .run()
                .unwrap_err()
                .to_string()
                .contains("already used")
        );
        session.device().snapshot = observed.clone();
        reopened
            .approve_restore(RESTORE, BOOTSTRAP, &observed, EXPIRES)
            .unwrap();
        session.restore(&reopened, RESTORE, || NOW).unwrap();
        let device = session.device();
        assert_eq!(
            &device.commands[commands.len()..],
            write_sequence_for([0x24])
        );
        assert_eq!(device.snapshot, setup.request.snapshot);
        assert_eq!(device.committed_snapshot, setup.request.snapshot);
    }
}

#[test]
fn reconciliation_does_not_replace_a_conflicting_pending_phase() {
    let setup = Setup::approved();
    setup.store.fail_intent_checkpoint_sync(0x2a);
    assert!(
        setup
            .run()
            .unwrap_err()
            .to_string()
            .contains("injected journal checkpoint directory sync failure")
    );
    let observed = setup.transport.device().snapshot.clone();
    let checkpoint = device_lock_path(&setup.store).with_extension("json");
    let unchanged = fs::read(&checkpoint).unwrap();
    let mut forged: serde_json::Value = serde_json::from_slice(&unchanged).unwrap();
    let revision = forged["revision"].as_u64().unwrap();
    forged["attempt"]["attempted_pages"] = serde_json::json!([0x24, 0x2a, 0x25]);
    let transition = checkpoint
        .with_extension("transitions")
        .join(format!("{revision:016x}.json"));
    let original = fs::read(&transition).unwrap();
    fs::write(&transition, serde_json::to_vec(&forged).unwrap()).unwrap();

    let error = setup
        .store
        .approve_restore(RESTORE, BOOTSTRAP, &observed, EXPIRES)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("transition differs from the trusted pending update")
    );
    assert_eq!(fs::read(&checkpoint).unwrap(), unchanged);
    assert_eq!(
        setup.transport.device().commands,
        [Command::InitialCommit, Command::Write(0x24)]
    );
    fs::write(&transition, original).unwrap();
    restart_with_injected_readback(&mut setup.transport.device());
    setup.approve_restore(RESTORE, &observed);
    setup
        .transport
        .restore(&setup.store, RESTORE, || NOW)
        .unwrap();
    assert_eq!(
        setup.transport.device().committed_snapshot,
        setup.request.snapshot
    );
}

#[test]
fn staging_residue_does_not_block_consumption_reconciliation() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
    setup.approve_restore(RESTORE, &observed);
    setup
        .store
        .fail_next_consumption(ConsumptionFault::BeforeCheckpoint);
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .is_err()
    );
    let checkpoint = device_lock_path(&setup.store).with_extension("json");
    let old: serde_json::Value = serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
    let next = old["revision"].as_u64().unwrap() + 1;
    let staging = checkpoint.with_extension("staging");
    let used = setup.store.used_path(&identity(), RESTORE).unwrap();
    fs::hard_link(&used, staging.join(".tmp-use")).unwrap();
    let transition = checkpoint
        .with_extension("transitions")
        .join(format!("{next:016x}.json"));
    fs::hard_link(&transition, staging.join(".tmp-transition")).unwrap();
    fs::write(staging.join(".tmp-partial"), b"{").unwrap();

    let reopened = setup.store.clone();
    let session = reopened.connect(&identity()).unwrap();
    assert!(
        session
            .restore(&reopened, RESTORE, || NOW)
            .unwrap_err()
            .to_string()
            .contains("already used")
    );
    reopened
        .approve_restore(3, BOOTSTRAP, &observed, EXPIRES)
        .unwrap();
    assert_eq!(
        session.device().commands,
        [Command::InitialCommit, Command::Write(0x24)]
    );
    session.restore(&reopened, 3, || NOW).unwrap();
    assert_eq!(session.device().committed_snapshot, setup.request.snapshot);
    assert_eq!(fs::read_dir(staging).unwrap().count(), 3);
}

#[test]
fn losing_the_controller_journal_never_revalidates_a_preissued_permit() {
    for lose_lock_too in [false, true] {
        let setup = Setup::approved();
        let backup_permit = 9;
        setup
            .store
            .approve_bootstrap(
                backup_permit,
                identity(),
                &setup.request,
                &setup.expected,
                EXPIRES,
            )
            .unwrap();
        let observed = setup.interrupt_bootstrap_after(Command::InitialCommit);
        assert_eq!(observed, setup.request.snapshot);

        let lock_path = device_lock_path(&setup.store);
        let journal = lock_path.with_extension("json");
        fs::remove_file(&journal).unwrap();
        if lose_lock_too {
            fs::remove_file(&lock_path).unwrap();
        }
        assert!(
            setup
                .store
                .used_path(&identity(), BOOTSTRAP)
                .unwrap()
                .is_file()
        );
        let reopened = setup.store.clone();
        for error in [
            setup
                .transport
                .bootstrap(&reopened, backup_permit, &setup.request, || NOW)
                .unwrap_err(),
            reopened
                .approve_bootstrap(10, identity(), &setup.request, &setup.expected, EXPIRES)
                .unwrap_err(),
        ] {
            let message = error.to_string();
            assert!(
                message.contains(if lose_lock_too {
                    "registered controller lock"
                } else {
                    "registered controller journal"
                }),
                "{error:#}"
            );
        }
        assert!(
            reopened
                .register_device(&identity(), &setup.request.snapshot)
                .is_err()
        );
        assert!(!journal.exists());
        assert_eq!(lock_path.exists(), !lose_lock_too);
        let device = setup.transport.device();
        assert_eq!(device.commands, [Command::InitialCommit]);
        assert_eq!(device.snapshot, observed);
    }
}

#[test]
fn valid_old_journal_cannot_override_surviving_consumption_history() {
    let setup = Setup::approved();
    let spare = 9;
    setup
        .store
        .approve_bootstrap(spare, identity(), &setup.request, &setup.expected, EXPIRES)
        .unwrap();
    let journal = device_lock_path(&setup.store).with_extension("json");
    let initial_journal = fs::read(&journal).unwrap();
    setup.interrupt_bootstrap_after(Command::InitialCommit);
    assert!(
        setup
            .transport
            .bootstrap(&setup.store, spare, &setup.request, || NOW)
            .unwrap_err()
            .to_string()
            .contains("stale approval")
    );

    fs::write(&journal, initial_journal).unwrap();
    assert!(
        setup
            .store
            .used_path(&identity(), BOOTSTRAP)
            .unwrap()
            .exists()
    );
    let reopened = setup.store.clone();
    let error = setup
        .transport
        .bootstrap(&reopened, spare, &setup.request, || NOW)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("contradicts the consumption history")
    );
    let error = reopened
        .approve_bootstrap(10, identity(), &setup.request, &setup.expected, EXPIRES)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("contradicts the consumption history")
    );
    assert!(!reopened.used_path(&identity(), spare).unwrap().exists());
    assert_eq!(setup.transport.device().commands, [Command::InitialCommit]);
}

#[test]
fn earlier_phase_of_the_same_generation_cannot_replace_active_recovery() {
    let setup = Setup::approved();
    let journal = device_lock_path(&setup.store).with_extension("json");
    let reserved = RefCell::new(None);
    let clock_reads = Cell::new(0);
    setup.transport.device().fault = Some(Fault::DisconnectAfter(Command::Write(0x24)));
    let error = setup
        .transport
        .bootstrap(&setup.store, BOOTSTRAP, &setup.request, || {
            if clock_reads.replace(clock_reads.get() + 1) == 2 {
                reserved.replace(Some(fs::read(&journal).unwrap()));
            }
            NOW
        })
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("mock connection lost after Write")
    );

    let observed = {
        let mut device = setup.transport.device();
        // Only the authorized flag took effect in this torn page. The layout
        // reads as Gamepad, so a replacement bootstrap would otherwise fit.
        device.restart();
        set_byte(&mut device.snapshot, 3, 0, 0, 0x11);
        device.snapshot.clone()
    };
    setup.approve_restore(RESTORE, &observed);
    let replacement = EditRequest {
        snapshot: observed.clone(),
        ..setup.request.clone()
    };
    let expected = plan(&replacement).unwrap();
    assert_eq!(
        expected.preview.support,
        elite_profiles::SupportLevel::ExperimentalBootstrap
    );

    let earlier = reserved.into_inner().unwrap();
    let earlier_record: serde_json::Value = serde_json::from_slice(&earlier).unwrap();
    let active_record: serde_json::Value =
        serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    assert_eq!(earlier_record["generation"], active_record["generation"]);
    assert_eq!(earlier_record["attempt"]["status"], "idle");
    assert_eq!(active_record["attempt"]["status"], "needs_recovery");
    fs::write(&journal, earlier).unwrap();
    assert!(
        setup
            .store
            .used_path(&identity(), BOOTSTRAP)
            .unwrap()
            .is_file()
    );

    let reopened = setup.store.clone();
    for error in [
        setup
            .transport
            .restore(&reopened, RESTORE, || NOW)
            .unwrap_err(),
        reopened
            .approve_bootstrap(9, identity(), &replacement, &expected.expected, EXPIRES)
            .unwrap_err(),
    ] {
        assert!(
            error
                .to_string()
                .contains("checkpoint contradicts the transition history")
        );
    }
    let device = setup.transport.device();
    assert_eq!(
        device.commands,
        [Command::InitialCommit, Command::Write(0x24)]
    );
    assert_eq!(device.snapshot, observed);
}

#[test]
fn rolling_back_both_phase_files_cannot_override_the_trusted_head() {
    let setup = Setup::approved();
    setup.interrupt_bootstrap_after(Command::Write(0x24));
    let checkpoint = device_lock_path(&setup.store).with_extension("json");
    let transitions = checkpoint.with_extension("transitions");
    let active = fs::read(&checkpoint).unwrap();
    let record: serde_json::Value = serde_json::from_slice(&active).unwrap();
    let revision = record["revision"].as_u64().unwrap();
    let latest = transitions.join(format!("{revision:016x}.json"));
    let reserved = fs::read(transitions.join(format!("{:016x}.json", revision - 1))).unwrap();
    let earlier: serde_json::Value = serde_json::from_slice(&reserved).unwrap();
    assert_eq!(earlier["generation"], record["generation"]);
    assert_eq!(earlier["attempt"]["status"], "idle");
    assert_eq!(record["attempt"]["status"], "needs_recovery");

    let observed = {
        let mut device = setup.transport.device();
        device.snapshot = setup.request.snapshot.clone();
        set_byte(&mut device.snapshot, 3, 0, 0, 0x11);
        device.snapshot.clone()
    };
    let setup = setup.reopen();
    setup.approve_restore(RESTORE, &observed);
    let replacement = EditRequest {
        snapshot: observed,
        ..setup.request.clone()
    };
    let expected = plan(&replacement).unwrap();
    assert_eq!(
        expected.preview.support,
        elite_profiles::SupportLevel::ExperimentalBootstrap
    );
    fs::write(&checkpoint, reserved).unwrap();
    fs::remove_file(&latest).unwrap();

    let reopened = setup.store.clone();
    let session = reopened.connect(&identity()).unwrap();
    for error in [
        session.restore(&reopened, RESTORE, || NOW).unwrap_err(),
        reopened
            .approve_bootstrap(9, identity(), &replacement, &expected.expected, EXPIRES)
            .unwrap_err(),
    ] {
        assert!(
            error
                .to_string()
                .contains("journal disagrees with the trusted head")
        );
    }
    assert!(!reopened.used_path(&identity(), RESTORE).unwrap().exists());
    assert!(!reopened.path.join("0000000000000009.permit.json").exists());
    assert!(
        reopened
            .used_path(&identity(), BOOTSTRAP)
            .unwrap()
            .is_file()
    );
    assert_eq!(
        session.device().commands,
        [Command::InitialCommit, Command::Write(0x24)]
    );

    fs::write(latest, &active).unwrap();
    fs::write(checkpoint, active).unwrap();
    let detached_journal = tempfile::tempdir().unwrap();
    let detached_authority = tempfile::tempdir().unwrap();
    let without_authority = PermitStore::create(
        detached_journal.path(),
        detached_authority.path(),
        MockControllers::default(),
    )
    .unwrap();
    let permit_name = format!("{RESTORE:016x}.permit.json");
    fs::copy(
        reopened.path.join(&permit_name),
        without_authority.path.join(&permit_name),
    )
    .unwrap();
    let error = session
        .restore(&without_authority, RESTORE, || NOW)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("permit issuance is not confirmed")
    );
    assert!(without_authority.connect(&identity()).is_err());
    assert!(
        without_authority
            .register_device(&identity(), &replacement.snapshot)
            .is_err()
    );
    session.restore(&reopened, RESTORE, || NOW).unwrap();
    assert_eq!(session.device().committed_snapshot, setup.request.snapshot);
}

#[test]
fn losing_the_latest_transition_blocks_an_unchanged_checkpoint() {
    let setup = Setup::approved();
    setup.interrupt_bootstrap_after(Command::InitialCommit);
    let journal = device_lock_path(&setup.store).with_extension("json");
    let checkpoint: serde_json::Value =
        serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    let revision = checkpoint["revision"].as_u64().unwrap();
    fs::remove_file(
        journal
            .with_extension("transitions")
            .join(format!("{revision:016x}.json")),
    )
    .unwrap();
    let reopened = setup.store.clone();
    let error = reopened
        .approve_bootstrap(9, identity(), &setup.request, &setup.expected, EXPIRES)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("transition history is incomplete")
    );
    assert_eq!(setup.transport.device().commands, [Command::InitialCommit]);
}

#[test]
fn missing_consumption_record_also_blocks_new_approval() {
    let setup = Setup::approved();
    setup.interrupt_bootstrap_after(Command::InitialCommit);
    fs::remove_file(setup.store.used_path(&identity(), BOOTSTRAP).unwrap()).unwrap();
    let reopened = setup.store.clone();
    let error = setup
        .transport
        .bootstrap(&reopened, BOOTSTRAP, &setup.request, || NOW)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("consumption history is incomplete")
    );
    let error = reopened
        .approve_bootstrap(9, identity(), &setup.request, &setup.expected, EXPIRES)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("consumption history is incomplete")
    );
    assert_eq!(setup.transport.device().commands, [Command::InitialCommit]);
}

#[test]
fn losing_a_completion_record_does_not_reopen_a_verified_attempt() {
    let setup = Setup::approved();
    assert!(matches!(setup.run().unwrap(), CompletionStatus::Verified));
    let completion = setup.store.path.join("0000000000000001.complete.json");
    assert!(completion.is_file());
    fs::remove_file(completion).unwrap();
    let reopened = setup.store.clone();
    let error = reopened
        .approve_restore(RESTORE, BOOTSTRAP, &setup.expected, EXPIRES)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("bootstrap attempt already verified")
    );
    assert!(setup.transport.restore(&reopened, RESTORE, || NOW).is_err());
    let device = setup.transport.device();
    assert_eq!(device.commands, write_sequence());
    assert_eq!(device.snapshot, setup.expected);
}

#[test]
fn completion_marker_conflicting_with_active_recovery_blocks_approval_and_execution() {
    assert_completion_marker_conflict(
        |marker| fs::write(marker, b"{").unwrap(),
        |marker| assert_eq!(fs::read(marker).unwrap(), b"{"),
    );
}

#[test]
fn dangling_completion_marker_blocks_approval_and_execution() {
    let missing_target = Path::new("absent-marker-target");
    assert_completion_marker_conflict(
        |marker| symlink(missing_target, marker).unwrap(),
        |marker| {
            assert_eq!(fs::read_link(marker).unwrap(), missing_target);
            assert!(!marker.parent().unwrap().join(missing_target).exists());
        },
    );
}

fn assert_completion_marker_conflict(
    create_marker: impl FnOnce(&Path),
    check_marker: impl FnOnce(&Path),
) {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
    setup.approve_restore(RESTORE, &observed);
    let marker = setup.store.path.join("0000000000000001.complete.json");
    create_marker(&marker);
    let checkpoint = device_lock_path(&setup.store).with_extension("json");
    let before = fs::read(&checkpoint).unwrap();

    let reopened = setup.store.clone();
    let session = reopened.connect(&identity()).unwrap();
    let approval = reopened.approve_restore(3, BOOTSTRAP, &observed, EXPIRES);
    let execution = session.restore(&reopened, RESTORE, || NOW);
    for error in [approval.unwrap_err(), execution.unwrap_err()] {
        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains("conflicts with NeedsRecovery"),
            "{error:#}"
        );
        assert!(
            diagnostic.contains("0000000000000001.complete.json"),
            "{error:#}"
        );
    }
    assert!(!reopened.path.join("0000000000000003.permit.json").exists());
    assert!(!reopened.used_path(&identity(), RESTORE).unwrap().exists());
    assert_eq!(fs::read(&checkpoint).unwrap(), before);
    check_marker(&marker);
    assert_eq!(session.device().snapshot, observed);
    assert_eq!(
        session.device().commands,
        [Command::InitialCommit, Command::Write(0x24)]
    );

    fs::remove_file(marker).unwrap();
    let status = session.restore(&reopened, RESTORE, || NOW).unwrap();
    assert!(matches!(status, CompletionStatus::Verified));
    assert_eq!(session.device().committed_snapshot, setup.request.snapshot);
}

#[test]
fn restore_marker_failure_distinguishes_verified_recovery_and_blocks_retry() {
    for needs_write in [true, false] {
        let setup = Setup::approved();
        let mut observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
        if !needs_write {
            let mut device = setup.transport.device();
            // A restart discards the visible, uncommitted bootstrap page.
            device.restart();
            observed = device.snapshot.clone();
        }
        setup.approve_restore(RESTORE, &observed);
        let marker = setup.store.path.join("0000000000000001.complete.json");
        let calls = Cell::new(0);
        let status = setup
            .transport
            .restore(&setup.store, RESTORE, || {
                if calls.replace(calls.get() + 1) == 2 {
                    // Fail publication after the recovery has been admitted.
                    fs::create_dir(&marker).unwrap();
                }
                NOW
            })
            .unwrap();
        let CompletionStatus::VerifiedWithMarkerError(error) = status else {
            panic!("expected a verified recovery with a marker error: {status:?}");
        };
        assert!(
            error.to_string().contains("0000000000000001.complete.json"),
            "{error:#}"
        );
        let checkpoint = device_lock_path(&setup.store).with_extension("json");
        let journal: serde_json::Value =
            serde_json::from_slice(&fs::read(checkpoint).unwrap()).unwrap();
        assert_eq!(journal["attempt"]["status"], "closed");
        assert_eq!(journal["attempt"]["attempt"], BOOTSTRAP);
        assert!(
            setup
                .store
                .used_path(&identity(), RESTORE)
                .unwrap()
                .is_file()
        );
        let commands = {
            let device = setup.transport.device();
            assert_eq!(device.snapshot, setup.request.snapshot);
            assert_eq!(device.committed_snapshot, setup.request.snapshot);
            assert_eq!(
                &device.commands[..2],
                [Command::InitialCommit, Command::Write(0x24)]
            );
            let recovery_commands = if needs_write {
                write_sequence_for([0x24])
            } else {
                Vec::new()
            };
            assert_eq!(&device.commands[2..], recovery_commands);
            device.commands.clone()
        };

        fs::remove_dir(marker).unwrap();
        let reopened = setup.store.clone();
        let session = reopened.connect(&identity()).unwrap();
        assert!(
            session
                .restore(&reopened, RESTORE, || NOW)
                .unwrap_err()
                .to_string()
                .contains("already used")
        );
        let error = reopened
            .approve_restore(3, BOOTSTRAP, &setup.request.snapshot, EXPIRES)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("bootstrap attempt already verified")
        );
        assert_eq!(session.device().commands, commands);
    }
}

#[test]
fn bootstrap_marker_failure_also_reports_verified_completion() {
    let setup = Setup::approved();
    let marker = setup.store.path.join("0000000000000001.complete.json");
    fs::create_dir(&marker).unwrap();
    let status = setup.run().unwrap();
    assert!(
        matches!(status, CompletionStatus::VerifiedWithMarkerError(error) if error.to_string().contains("0000000000000001.complete.json"))
    );
    let device = setup.transport.device();
    assert_eq!(device.snapshot, setup.expected);
    assert_eq!(device.committed_snapshot, setup.expected);
    assert_eq!(device.commands, write_sequence());
}

#[test]
fn failed_recovery_invalidates_permits_issued_before_its_begin() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::FinalCommit);
    setup.approve_restore(RESTORE, &observed);
    setup.approve_restore(3, &observed);
    setup.transport.device().fault = Some(Fault::DisconnectAfter(Command::InitialCommit));
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .is_err()
    );

    {
        let mut device = setup.transport.device();
        assert_eq!(device.snapshot, observed);
        device.restart();
    }
    let reopened = setup.store.clone();
    let error = setup.transport.restore(&reopened, 3, || NOW).unwrap_err();
    assert!(error.to_string().contains("stale approval"));
    assert_eq!(
        setup.transport.device().commands,
        [write_sequence(), vec![Command::InitialCommit]].concat()
    );

    reopened
        .approve_restore(4, BOOTSTRAP, &observed, EXPIRES)
        .unwrap();
    setup.transport.restore(&reopened, 4, || NOW).unwrap();
    let device = setup.transport.device();
    assert_eq!(device.snapshot, setup.request.snapshot);
    assert_eq!(
        device.commands[write_sequence().len() + 1..],
        write_sequence()
    );
}

#[test]
fn expiry_before_begin_cannot_authorize_rollback_of_a_later_gamepad_edit() {
    let setup = Setup::approved();
    let calls = Cell::new(0);
    let deadline = || [NOW, NOW, EXPIRES][calls.replace(calls.get() + 1)];
    let error = setup
        .transport
        .bootstrap(&setup.store, BOOTSTRAP, &setup.request, deadline)
        .unwrap_err();
    assert!(error.to_string().contains("expired before mock write"));
    assert!(
        setup
            .store
            .used_path(&identity(), BOOTSTRAP)
            .unwrap()
            .is_file()
    );
    assert!(setup.transport.device().commands.is_empty());

    let mut ordinary = setup.request.clone();
    ordinary.edits = vec![Edit {
        input: "P1".into(),
        output: "pad:4".into(),
    }];
    let later_snapshot = plan_for_write(&ordinary).unwrap().expected;
    setup.transport.device().snapshot = later_snapshot.clone();
    let reopened = setup.store.clone();
    let error = reopened
        .approve_restore(RESTORE, BOOTSTRAP, &later_snapshot, EXPIRES + 100)
        .unwrap_err();
    assert!(error.to_string().contains("no page write intent"));
    assert!(
        setup
            .transport
            .restore(&reopened, RESTORE, || EXPIRES + 1)
            .is_err()
    );
    let device = setup.transport.device();
    assert!(device.commands.is_empty());
    assert_eq!(device.snapshot, later_snapshot);
}

#[test]
fn separately_approved_restore_recovers_after_each_interrupted_page_write() {
    for (written, id) in page_order(3).into_iter().enumerate() {
        let setup = Setup::approved();
        let observed = setup.interrupt_bootstrap_after(Command::Write(id));
        let commands = write_sequence();
        let failed_prefix = &commands[..written + 2];
        assert_eq!(setup.transport.device().commands, failed_prefix);
        setup.approve_restore(RESTORE, &observed);
        let outcome = setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .unwrap();
        assert!(matches!(outcome, CompletionStatus::Verified));
        let device = setup.transport.device();
        assert_eq!(device.snapshot, setup.request.snapshot);
        assert_eq!(device.committed_snapshot, setup.request.snapshot);
        assert_eq!(
            &device.commands[failed_prefix.len()..],
            write_sequence_for(page_order(3).into_iter().take(written + 1))
        );
    }
}

#[test]
fn restore_does_not_send_a_write_for_the_first_unattempted_page() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
    setup.approve_restore(RESTORE, &observed);
    setup.transport.device().fault = Some(Fault::DisconnectAfter(Command::Write(0x2a)));

    let status = setup
        .transport
        .restore(&setup.store, RESTORE, || NOW)
        .unwrap();
    assert!(matches!(status, CompletionStatus::Verified));
    let device = setup.transport.device();
    assert_eq!(
        device.commands,
        [
            Command::InitialCommit,
            Command::Write(0x24),
            Command::InitialCommit,
            Command::Write(0x24),
            Command::Init,
            Command::FinalCommit
        ]
    );
    assert_eq!(device.snapshot, setup.request.snapshot);
    assert_eq!(device.committed_snapshot, setup.request.snapshot);
}

#[test]
fn restore_rejects_a_later_edit_to_an_unattempted_page() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
    assert_eq!(observed[2].pages[1], setup.request.snapshot[2].pages[1]);
    setup.approve_restore(RESTORE, &observed);

    let mut later = observed;
    set_byte(&mut later, 3, 1, 28, 0x42);
    assert_ne!(later[2].pages[1], setup.request.snapshot[2].pages[1]);
    setup.transport.device().snapshot = later.clone();
    let reopened = setup.store.clone();
    let error = setup
        .transport
        .restore(&reopened, RESTORE, || NOW)
        .unwrap_err();
    assert!(error.to_string().contains("live source"));
    let error = reopened
        .approve_restore(3, BOOTSTRAP, &later, EXPIRES)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("page 2a differs outside the bootstrap write intents")
    );

    let device = setup.transport.device();
    assert_eq!(
        device.commands,
        [Command::InitialCommit, Command::Write(0x24)]
    );
    assert_eq!(device.snapshot, later);
}

#[test]
fn restore_rejects_unrelated_bytes_even_inside_an_attempted_page() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
    let original = hex::decode(&setup.request.snapshot[2].pages[0].hex).unwrap();
    let expected = hex::decode(&setup.expected[2].pages[0].hex).unwrap();
    assert_eq!(original[28], expected[28]);
    assert!(![original[1], expected[1]].contains(&0x44));
    for (offset, unrelated) in [(28, original[28] ^ 1), (1, 0x44)] {
        let mut later = observed.clone();
        set_byte(&mut later, 3, 0, offset, unrelated);
        setup.transport.device().snapshot = later.clone();
        let error = setup
            .store
            .approve_restore(RESTORE, BOOTSTRAP, &later, EXPIRES)
            .unwrap_err();
        assert!(error.to_string().contains(&format!(
            "page 24 byte {offset} differs from both approved snapshots"
        )));
        let device = setup.transport.device();
        assert_eq!(device.snapshot, later);
        assert_eq!(
            device.commands,
            [Command::InitialCommit, Command::Write(0x24)]
        );
    }
}

#[test]
fn restore_preserves_unrelated_committed_bytes_when_visible_source_is_approved() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
    setup.approve_restore(RESTORE, &observed);
    let mut unrelated = setup.request.snapshot.clone();
    let original = hex::decode(&unrelated[2].pages[0].hex).unwrap()[28];
    let expected = hex::decode(&setup.expected[2].pages[0].hex).unwrap()[28];
    assert_eq!(original, expected);
    set_byte(&mut unrelated, 3, 0, 28, original ^ 0x80);
    setup.transport.device().committed_snapshot = unrelated.clone();

    let error = setup
        .store
        .approve_restore(3, BOOTSTRAP, &observed, EXPIRES)
        .unwrap_err();
    assert!(format!("{error:#}").contains("page 24 byte 28 differs from both approved snapshots"));
    assert!(
        !setup
            .store
            .path
            .join("0000000000000003.permit.json")
            .exists()
    );
    let error = setup
        .transport
        .restore(&setup.store, RESTORE, || NOW)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("committed source differs from approval")
    );
    assert!(
        !setup
            .store
            .used_path(&identity(), RESTORE)
            .unwrap()
            .exists()
    );
    assert!(
        !setup
            .store
            .path
            .join("0000000000000001.complete.json")
            .exists()
    );
    let mut device = setup.transport.device();
    assert_eq!(
        device.commands,
        [Command::InitialCommit, Command::Write(0x24)]
    );
    assert_eq!(device.snapshot, observed);
    assert_eq!(device.committed_snapshot, unrelated);

    // A different valid committed source also requires its own fresh approval.
    device.committed_snapshot = observed.clone();
    drop(device);
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .is_err()
    );
    setup.approve_restore(3, &observed);
    setup.transport.restore(&setup.store, 3, || NOW).unwrap();
    assert_eq!(
        setup.transport.device().committed_snapshot,
        setup.request.snapshot
    );
}

#[test]
fn bootstrap_cannot_overwrite_a_committed_snapshot_that_differs_from_approval() {
    let setup = Setup::approved();
    setup.transport.device().committed_snapshot = setup.expected.clone();
    let error = setup.run().unwrap_err();
    assert!(
        error
            .to_string()
            .contains("committed source differs from approval")
    );
    assert!(
        !setup
            .store
            .used_path(&identity(), BOOTSTRAP)
            .unwrap()
            .exists()
    );
    let device = setup.transport.device();
    assert!(device.commands.is_empty());
    assert_eq!(device.snapshot, setup.request.snapshot);
    assert_eq!(device.committed_snapshot, setup.expected);
}

#[test]
fn matching_checkpoint_and_head_cannot_remove_a_trusted_write_intent() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x2a));
    setup.approve_restore(RESTORE, &observed);

    // Rewrite both files at the same revision and omit the second intent.
    let journal = device_lock_path(&setup.store).with_extension("json");
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    record["attempt"]["attempted_pages"] = serde_json::json!([0x24]);
    let revision = record["revision"].as_u64().unwrap();
    let bytes = serde_json::to_vec(&record).unwrap();
    fs::write(&journal, &bytes).unwrap();
    fs::write(
        journal
            .with_extension("transitions")
            .join(format!("{revision:016x}.json")),
        &bytes,
    )
    .unwrap();

    let error = setup
        .transport
        .restore(&setup.store, RESTORE, || NOW)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("controller journal disagrees with the trusted head")
    );
    assert!(
        !setup
            .store
            .used_path(&identity(), RESTORE)
            .unwrap()
            .exists()
    );
    let device = setup.transport.device();
    assert_eq!(
        device.commands,
        [
            Command::InitialCommit,
            Command::Write(0x24),
            Command::Write(0x2a)
        ]
    );
    assert_eq!(device.snapshot, observed);
}

#[test]
fn separate_restore_can_repair_an_observed_partial_slot_with_unknown_format() {
    let setup = Setup::approved();
    let mut observed = setup.interrupt_bootstrap_after(Command::Write(0x2a));
    assert_ne!(observed, setup.request.snapshot);
    assert_ne!(observed, setup.expected);
    assert_eq!(observed[..2], setup.request.snapshot[..2]);

    // A torn keyboard mask mixes before/after bytes into an unsupported layout.
    let original_mask_high = hex::decode(&setup.request.snapshot[2].pages[0].hex).unwrap()[54];
    set_byte(&mut observed, 3, 0, 54, original_mask_high);
    setup.transport.device().snapshot = observed.clone();
    let mut ordinary = setup.request.clone();
    ordinary.snapshot = observed.clone();
    ordinary.edits = vec![Edit {
        input: "A".into(),
        output: "pad:5".into(),
    }];
    assert!(plan_for_write(&ordinary).is_err());

    let partial_commands = vec![
        Command::InitialCommit,
        Command::Write(0x24),
        Command::Write(0x2a),
    ];
    assert!(setup.run().is_err());
    assert!(
        setup
            .transport
            .restore(&setup.store, BOOTSTRAP, || NOW)
            .is_err()
    );
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .is_err()
    );
    assert_eq!(setup.transport.device().commands, partial_commands);
    setup.approve_restore(RESTORE, &observed);
    let reopened = setup.store.clone();
    setup.transport.restore(&reopened, RESTORE, || NOW).unwrap();
    assert!(setup.transport.restore(&reopened, RESTORE, || NOW).is_err());
    assert!(
        reopened
            .approve_restore(3, BOOTSTRAP, &observed, EXPIRES)
            .is_err()
    );
    let device = setup.transport.device();
    assert_eq!(device.snapshot, setup.request.snapshot);
    assert_eq!(
        device.commands,
        [partial_commands, write_sequence_for([0x24, 0x2a])].concat()
    );
}

#[test]
fn restore_stops_on_unreadable_page_or_drift_in_the_approved_source() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
    setup.approve_restore(RESTORE, &observed);
    {
        let mut device = setup.transport.device();
        device.readable = false;
    }
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .unwrap_err()
            .to_string()
            .contains("cannot be read")
    );
    {
        let mut device = setup.transport.device();
        device.readable = true;
        device.snapshot[2].pages[1].hex.pop();
    }
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .is_err()
    );
    {
        let mut device = setup.transport.device();
        device.snapshot = observed.clone();
        set_byte(&mut device.snapshot, 3, 1, 28, 0x42);
    }
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .unwrap_err()
            .to_string()
            .contains("live source")
    );
    {
        let mut device = setup.transport.device();
        device.snapshot = observed;
        device.identity.firmware = "changed".into();
    }
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .unwrap_err()
            .to_string()
            .contains("identity or firmware")
    );
    assert_eq!(
        setup.transport.device().commands,
        [Command::InitialCommit, Command::Write(0x24)]
    );
}

#[test]
fn a_failed_restore_consumes_its_own_permit_and_needs_fresh_approval() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x2a));
    setup.approve_restore(RESTORE, &observed);
    setup.transport.device().fault = Some(Fault::DisconnectAfter(Command::Write(0x24)));
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .is_err()
    );
    let changed = {
        let mut device = setup.transport.device();
        assert_eq!(device.commands.len(), 5);
        restart_with_injected_readback(&mut device);
        device.snapshot.clone()
    };
    assert_ne!(changed, observed);
    assert_ne!(changed, setup.request.snapshot);
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .unwrap_err()
            .to_string()
            .contains("already used")
    );
    assert_eq!(setup.transport.device().commands.len(), 5);
    setup.approve_restore(3, &changed);
    setup.transport.restore(&setup.store, 3, || NOW).unwrap();
    assert_eq!(setup.transport.device().snapshot, setup.request.snapshot);
}

#[test]
fn unresolved_attempt_blocks_a_new_bootstrap_and_preserves_its_backup() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x2a));
    setup.approve_restore(RESTORE, &observed);
    setup.transport.device().fault = Some(Fault::DisconnectAfter(Command::Write(0x24)));
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .is_err()
    );
    let partial = {
        let mut device = setup.transport.device();
        restart_with_injected_readback(&mut device);
        device.snapshot.clone()
    };
    assert_eq!(partial[2].pages[0], setup.request.snapshot[2].pages[0]);
    assert_ne!(partial[2].pages[1], setup.request.snapshot[2].pages[1]);
    let request_b = EditRequest {
        snapshot: partial.clone(),
        ..setup.request.clone()
    };
    let plan_b = plan(&request_b).unwrap();
    assert_eq!(
        plan_b.preview.support,
        elite_profiles::SupportLevel::ExperimentalBootstrap
    );
    let reopened = setup.store.clone();
    let error = reopened
        .approve_bootstrap(3, identity(), &request_b, &plan_b.expected, EXPIRES)
        .unwrap_err();
    assert!(error.to_string().contains("still requires recovery"));
    assert_eq!(setup.transport.device().commands.len(), 5);

    reopened
        .approve_restore(4, BOOTSTRAP, &partial, EXPIRES)
        .unwrap();
    setup.transport.restore(&reopened, 4, || NOW).unwrap();
    assert_eq!(setup.transport.device().snapshot, setup.request.snapshot);
    reopened
        .approve_bootstrap(5, identity(), &setup.request, &setup.expected, EXPIRES)
        .unwrap();
}

#[test]
fn verified_original_snapshot_can_close_an_attempt_without_writing_again() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::FinalCommit);
    assert_eq!(setup.transport.device().committed_snapshot, observed);
    setup.approve_restore(RESTORE, &observed);
    setup.transport.device().fault = Some(Fault::DisconnectAfter(Command::FinalCommit));
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .is_err()
    );
    let commands = {
        let mut device = setup.transport.device();
        assert_eq!(device.snapshot, setup.request.snapshot);
        assert_eq!(device.committed_snapshot, setup.request.snapshot);
        device.restart();
        device.commands.clone()
    };
    setup.approve_restore(3, &setup.request.snapshot);
    setup.transport.restore(&setup.store, 3, || NOW).unwrap();
    assert_eq!(setup.transport.device().commands, commands);
    assert!(
        setup
            .store
            .approve_restore(4, BOOTSTRAP, &observed, EXPIRES)
            .is_err()
    );
}

#[test]
fn a_second_session_cannot_close_recovery_with_a_stale_device_copy() {
    let setup = Setup::approved();
    let reopened = setup.store.clone();
    let second = reopened.connect(&identity()).unwrap();
    assert_eq!(second.device().committed_snapshot, setup.request.snapshot);
    let observed = setup.interrupt_bootstrap_after(Command::FinalCommit);
    assert_ne!(observed, setup.request.snapshot);
    assert_eq!(second.device().committed_snapshot, observed);
    let error = reopened
        .approve_restore(RESTORE, BOOTSTRAP, &setup.request.snapshot, EXPIRES)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("live source differs from recovery approval")
    );
    assert!(!reopened.path.join("0000000000000002.permit.json").exists());
    reopened
        .approve_restore(RESTORE, BOOTSTRAP, &observed, EXPIRES)
        .unwrap();

    let foreign_directory = tempfile::tempdir().unwrap();
    let foreign_authority = tempfile::tempdir().unwrap();
    let foreign_store = PermitStore::create(
        foreign_directory.path(),
        foreign_authority.path(),
        MockControllers::default(),
    )
    .unwrap();
    foreign_store
        .register_device(&identity(), &observed)
        .unwrap();
    let foreign = foreign_store.connect(&identity()).unwrap();
    let error = foreign.restore(&reopened, RESTORE, || NOW).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("different controller registration")
    );
    assert!(foreign.device().commands.is_empty());
    assert!(!reopened.used_path(&identity(), RESTORE).unwrap().exists());
    assert!(
        !reopened
            .path
            .join("0000000000000001.complete.json")
            .exists()
    );
    assert_eq!(setup.transport.device().commands, write_sequence());

    second.restore(&reopened, RESTORE, || NOW).unwrap();
    let device = setup.transport.device();
    assert_eq!(
        device.commands,
        [write_sequence(), write_sequence()].concat()
    );
    assert_eq!(device.committed_snapshot, setup.request.snapshot);
}

#[test]
fn recovery_interrupted_before_commit_cannot_close_from_visible_backup() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::FinalCommit);
    setup.approve_restore(RESTORE, &observed);
    setup.transport.device().fault = Some(Fault::DisconnectAfter(Command::Write(0x2b)));
    assert!(
        setup
            .transport
            .restore(&setup.store, RESTORE, || NOW)
            .is_err()
    );
    let interrupted = {
        let mut device = setup.transport.device();
        assert_eq!(device.snapshot, setup.request.snapshot);
        assert_eq!(device.committed_snapshot, observed);
        assert_eq!(
            &device.commands[write_sequence().len()..],
            [
                Command::InitialCommit,
                Command::Write(0x24),
                Command::Write(0x2a),
                Command::Write(0x25),
                Command::Write(0x2b)
            ]
        );
        restart_with_injected_readback(&mut device);
        device.commands.clone()
    };
    setup.approve_restore(3, &setup.request.snapshot);
    let reopened = setup.store.clone();
    let error = setup.transport.restore(&reopened, 3, || NOW).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("visible backup is not committed")
    );
    assert!(!reopened.used_path(&identity(), 3).unwrap().exists());
    assert!(
        !setup
            .store
            .path
            .join("0000000000000001.complete.json")
            .exists()
    );
    {
        let mut device = setup.transport.device();
        assert_eq!(device.commands, interrupted);
        // A mock restart discards the uncommitted view.
        device.restart();
    }
    assert!(
        setup
            .transport
            .restore(&reopened, 3, || NOW)
            .unwrap_err()
            .to_string()
            .contains("live source differs")
    );
    reopened
        .approve_restore(4, BOOTSTRAP, &observed, EXPIRES)
        .unwrap();
    setup.transport.restore(&reopened, 4, || NOW).unwrap();
    let device = setup.transport.device();
    assert_eq!(&device.commands[interrupted.len()..], write_sequence());
    assert_eq!(device.snapshot, setup.request.snapshot);
    assert_eq!(device.committed_snapshot, setup.request.snapshot);
    assert!(
        setup
            .store
            .path
            .join("0000000000000001.complete.json")
            .is_file()
    );
}

#[test]
fn readback_or_commit_failure_cannot_report_success_or_retry() {
    for fault in [
        Fault::DisconnectAfter(Command::FinalCommit),
        Fault::UnreadableAfterCommit,
        Fault::CorruptAfterCommit,
    ] {
        let setup = Setup::approved();
        setup.transport.device().fault = Some(fault);
        assert!(setup.run().is_err());
        assert!(
            setup
                .run()
                .unwrap_err()
                .to_string()
                .contains("already used")
        );
        let device = setup.transport.device();
        assert_eq!(device.commands, write_sequence());
        assert!(
            !setup
                .store
                .path
                .join("0000000000000001.complete.json")
                .exists()
        );
        if matches!(fault, Fault::CorruptAfterCommit) {
            let error = setup
                .store
                .approve_restore(RESTORE, BOOTSTRAP, &device.snapshot, EXPIRES)
                .unwrap_err();
            assert!(error.to_string().contains("another slot"));
        }
    }
}

#[test]
fn damaged_backup_blocks_restore_even_with_approval() {
    let setup = Setup::approved();
    let observed = setup.interrupt_bootstrap_after(Command::Write(0x24));
    setup.approve_restore(RESTORE, &observed);
    let mut altered = setup.request.snapshot.clone();
    set_byte(&mut altered, 3, 1, 28, 0x42);
    let path = setup.store.used_path(&identity(), BOOTSTRAP).unwrap();
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["backup"] = serde_json::to_value(altered).unwrap();
    fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    let error = setup
        .transport
        .restore(&setup.store, RESTORE, || NOW)
        .unwrap_err();
    assert!(error.to_string().contains("backup hash mismatch"));
    assert_eq!(
        setup.transport.device().commands,
        [Command::InitialCommit, Command::Write(0x24)]
    );
}
