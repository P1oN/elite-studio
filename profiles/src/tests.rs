use super::*;

fn fixture() -> Snapshot {
    serde_json::from_str(include_str!("../../helper/testdata/profiles-before.json")).unwrap()
}

fn edit(input: &str, output: &str) -> Edit {
    Edit {
        input: input.to_owned(),
        output: output.to_owned(),
    }
}

fn request() -> EditRequest {
    let edits = [
        ("P1", "key:9"),
        ("P2", "key:10"),
        ("P3", "key:8"),
        ("P4", "key:12"),
    ]
    .map(|(input, output)| edit(input, output))
    .into();
    EditRequest {
        slot: 3,
        snapshot: fixture(),
        edits,
    }
}

fn bootstrap_request() -> EditRequest {
    EditRequest {
        snapshot: serde_json::from_str(include_str!(
            "../../helper/testdata/profiles-no-keyboard-reference.json"
        ))
        .unwrap(),
        ..request()
    }
}

fn set_byte(snapshot: &mut Snapshot, slot: usize, page: usize, offset: usize, value: u8) {
    let entry = &mut snapshot[slot - 1].pages[page];
    let mut bytes = hex::decode(&entry.hex).unwrap();
    bytes[offset] = value;
    entry.hex = hex::encode(bytes);
}

#[test]
fn plan_preserves_all_unrelated_bytes_and_page_order() {
    let mut req = request();
    for (page, offset, value) in [
        (0, 28, 72),
        (0, 32, 122),
        (1, 43, 54),
        (2, 15, 46),
        (3, 36, 201),
    ] {
        set_byte(&mut req.snapshot, 3, page, offset, value);
    }
    let plan = plan(&req).unwrap();
    assert_eq!(plan.preview.changes.len(), 4);
    assert!(plan.preview.page_flags_changed);
    let mut expected = decode_snapshot(&req.snapshot).unwrap();
    for id in [0x24, 0x2a, 0x25, 0x2b] {
        expected.get_mut(&id).unwrap()[0] |= 1;
    }
    let standard = expected.get_mut(&0x24).unwrap();
    standard[1..5].copy_from_slice(&[0x42, 0x43, 0x41, 0x45]);
    standard[53..55].copy_from_slice(&[0xc0, 3]);
    assert_eq!(decode_snapshot(&plan.expected).unwrap(), expected);
    assert_eq!(plan.pages.len(), 4);
    for id in [0x24, 0x2a, 0x25, 0x2b] {
        assert_eq!(plan.pages[&id], expected[&id]);
    }
}

#[test]
fn edit_existing_keyboard_profile_and_switch_back_to_gamepad() {
    let mut req = request();
    req.snapshot = plan(&req).unwrap().expected;
    req.edits = vec![edit("A", "pad:5"), edit("P1", "key:10")];
    let next = plan(&req).unwrap();
    assert!(!next.preview.page_flags_changed);
    let mut expected = decode_snapshot(&req.snapshot).unwrap();
    expected.get_mut(&0x24).unwrap()[1] = 0x43;
    expected.get_mut(&0x24).unwrap()[5] = 5;
    assert_eq!(decode_snapshot(&next.expected).unwrap(), expected);
    assert!(
        next.preview
            .conflicts
            .iter()
            .any(|c| c.output.value == "key:10" && c.inputs == ["P1", "P2"])
    );
    assert!(
        next.preview
            .conflicts
            .iter()
            .any(|c| c.output.value == "pad:5" && c.inputs == ["A", "B"])
    );

    req.snapshot = next.expected;
    req.edits = vec![
        edit("P1", "pad:5"),
        edit("P2", "pad:7"),
        edit("P3", "pad:4"),
        edit("P4", "pad:6"),
    ];
    let restored = plan(&req).unwrap();
    assert_eq!(restored.pages[&0x24][53..55], [0, 0]);
    assert_eq!(restored.pages[&0x24][5], 5);
}

#[test]
fn rejects_unrecognised_page_formats_and_exposes_read_only_reasons() {
    let mut req = request();
    set_byte(&mut req.snapshot, 1, 0, 53, 0); // Remove the only keyboard reference.
    set_byte(&mut req.snapshot, 3, 0, 5, 0x20); // Cannot prove the Gamepad source is safe.
    assert!(plan(&req).is_err());
    let result = describe(req.snapshot, None).unwrap();
    assert!(result.slots[0].assignments[0].options.is_empty());
    assert!(result.slots[1].assignments[0].options.is_empty());
    assert_eq!(
        result.slots[2].assignments[0].keyboard_reason.as_deref(),
        Some(KEYBOARD_SOURCE_REASON)
    );

    for (page, offset) in [(0, 17), (0, 53), (3, 0)] {
        let mut req = request();
        set_byte(&mut req.snapshot, 3, page, offset, 0x30);
        req.edits = vec![edit("A", "pad:5")];
        assert!(plan(&req).is_err());
        let result = describe(req.snapshot, None).unwrap();
        assert!(
            result.slots[2]
                .assignments
                .iter()
                .all(|a| a.options.is_empty() && a.reason.is_some())
        );
    }
    let mut snapshot = fixture();
    set_byte(&mut snapshot, 3, 1, 53, 1);
    let result = describe(snapshot, None).unwrap();
    let shift = &result.slots[2].shift_assignments;
    assert_eq!(shift.len(), 16);
    assert!(
        shift
            .iter()
            .all(|a| a.current.value.starts_with("unknown:") && a.options.is_empty())
    );
}

#[test]
fn bootstrap_keyboard_without_reference_builds_expected_plan() {
    let req = bootstrap_request();
    let source = decode_snapshot(&req.snapshot).unwrap();
    for id in [0x20, 0x26, 0x22, 0x28, 0x24, 0x2a] {
        assert!(mode(&source[&id]) == Mode::Gamepad);
    }
    let read = describe(req.snapshot.clone(), None).unwrap();
    assert_eq!(
        read.slots[2].keyboard_support,
        SupportLevel::ExperimentalBootstrap
    );
    assert!(read.slots[2].assignments[..4].iter().all(|assignment| {
        assignment
            .options
            .iter()
            .any(|option| option.value == "key:12")
    }));
    let result = plan(&req).unwrap();
    assert_eq!(result.preview.support, SupportLevel::ExperimentalBootstrap);
    assert_eq!(
        result.preview.write_restriction.as_deref(),
        Some(BOOTSTRAP_WRITE_RESTRICTION)
    );
    assert!(!result.preview.removes_last_keyboard_reference);
    assert_eq!(result.pages[&0x24][1..5], [0x42, 0x43, 0x41, 0x45]);
    assert_eq!(result.pages[&0x24][53..55], [0xc0, 0x03]);
    let after = describe(result.expected, None).unwrap();
    for (assignment, edit) in after.slots[2].assignments.iter().zip(&req.edits) {
        assert_eq!(assignment.current.value, edit.output);
    }
}

#[test]
fn bootstrap_preserves_every_unrelated_byte() {
    let req = bootstrap_request();
    let before = decode_snapshot(&req.snapshot).unwrap();
    let result = plan(&req).unwrap();
    let after = decode_snapshot(&result.expected).unwrap();
    assert_eq!(before.len(), 12);
    assert_eq!(
        result.pages.keys().copied().collect::<Vec<_>>(),
        [0x24, 0x25, 0x2a, 0x2b]
    );
    for (id, old) in before {
        let new = &after[&id];
        let differences: Vec<_> = old
            .iter()
            .zip(new)
            .enumerate()
            .filter_map(|(offset, (a, b))| (a != b).then_some(offset))
            .collect();
        let allowed: &[usize] = match id {
            0x24 => &[0, 1, 2, 3, 4, 53, 54],
            0x25 | 0x2a | 0x2b => &[0],
            _ => &[],
        };
        assert_eq!(differences, allowed, "page {id:02X}");
        if let Some(replacement) = result.pages.get(&id) {
            assert_eq!((old[0], new[0]), (0x10, 0x11));
            assert_eq!(replacement, new);
        }
    }
}

#[test]
fn bootstrap_encodes_all_function_keys() {
    let codes = [
        0x3a, 0x3b, 0x3c, 0x3d, 0x3e, 0x3f, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45,
    ];
    for (index, &code) in codes.iter().enumerate() {
        for paddle in 0..4 {
            let mut req = bootstrap_request();
            req.edits[paddle].output = format!("key:{}", index + 1);
            let planned = plan(&req).unwrap();
            assert_eq!(planned.pages[&0x24][paddle + 1], code);
        }
    }
}

#[test]
fn bootstrap_is_deterministic() {
    let req = bootstrap_request();
    let first = plan(&req).unwrap();
    let next = plan(&req).unwrap();
    assert_eq!(first.preview, next.preview);
    assert_eq!(first.pages, next.pages);
    assert_eq!(first.expected, next.expected);
    let mut reordered = req;
    reordered.edits.reverse();
    assert_eq!(first.preview, plan(&reordered).unwrap().preview);
}

#[test]
fn bootstrap_does_not_mutate_source_snapshot() {
    let req = bootstrap_request();
    let source = req.snapshot.clone();
    let result = plan(&req).unwrap();
    assert_ne!(result.expected, source);
    assert_eq!(req.snapshot, source);
}

#[test]
fn bootstrap_preserves_non_default_profile_settings() {
    let mut req = bootstrap_request();
    for (page, offset, value) in [
        (0, 5, 0),
        (0, 28, 72),
        (0, 32, 122),
        (0, 49, 20),
        (0, 55, 7),
        (1, 0, 0x11),
        (1, 43, 54),
        (2, 15, 46),
        (3, 36, 201),
    ] {
        set_byte(&mut req.snapshot, 3, page, offset, value);
    }
    let mut expected = req.snapshot.clone();
    for (offset, value) in [
        (1, 0x42),
        (2, 0x43),
        (3, 0x41),
        (4, 0x45),
        (53, 0xc0),
        (54, 3),
    ] {
        set_byte(&mut expected, 3, 0, offset, value);
    }
    for page in [0, 2, 3] {
        set_byte(&mut expected, 3, page, 0, 0x11);
    }
    assert_eq!(plan(&req).unwrap().expected, expected);
}

#[test]
fn bootstrap_duplicate_function_keys_reports_conflicts() {
    let mut req = bootstrap_request();
    req.edits[1].output = "key:9".into();
    let offline = plan(&req).unwrap();
    assert_eq!(
        offline.preview.conflicts,
        vec![Conflict {
            output: Mapping::FunctionKey(9).output(),
            inputs: vec!["P1".into(), "P2".into()]
        }]
    );
    req.snapshot = fixture();
    assert_eq!(
        offline.preview.conflicts,
        plan_for_write(&req).unwrap().preview.conflicts
    );
}

#[test]
fn existing_reference_path_remains_supported() {
    let req = request();
    let supported = plan_for_write(&req).unwrap();
    assert_eq!(supported.preview.support, SupportLevel::Supported);
    assert_eq!(supported.preview.write_restriction, None);
    assert_eq!(supported.pages, plan(&bootstrap_request()).unwrap().pages);
}

#[test]
fn ambiguous_keyboard_pages_do_not_qualify_as_references() {
    for (offset, value) in [(0, 0xff), (55, 0x80)] {
        let mut req = request();
        set_byte(&mut req.snapshot, 1, 0, offset, value);
        let read = describe(req.snapshot.clone(), None).unwrap();
        assert_eq!(
            read.slots[2].keyboard_support,
            SupportLevel::ExperimentalBootstrap
        );
        assert_eq!(
            plan(&req).unwrap().preview.support,
            SupportLevel::ExperimentalBootstrap
        );
        assert!(plan_for_write(&req).is_err());

        // Once the target also has a known Keyboard layout, it is the last reference.
        req.snapshot[2].pages[0].hex = fixture()[0].pages[0].hex.clone();
        req.edits = vec![
            edit("P1", "pad:5"),
            edit("P2", "pad:7"),
            edit("P3", "pad:4"),
            edit("P4", "pad:6"),
        ];
        assert!(
            plan_for_write(&req)
                .unwrap()
                .preview
                .removes_last_keyboard_reference
        );
    }
}

#[test]
fn alternate_marker_makes_target_layout_read_only_in_both_modes() {
    let mut gamepad_edit = bootstrap_request();
    gamepad_edit.edits = vec![edit("P1", "pad:4")];
    let mut return_to_gamepad = request();
    return_to_gamepad.snapshot[2].pages[0].hex = fixture()[0].pages[0].hex.clone();
    return_to_gamepad.edits = vec![
        edit("P1", "pad:5"),
        edit("P2", "pad:7"),
        edit("P3", "pad:4"),
        edit("P4", "pad:6"),
    ];

    for mut req in [
        bootstrap_request(),
        request(),
        gamepad_edit,
        return_to_gamepad,
    ] {
        assert!(plan(&req).is_ok());
        for marker in [0x80, 0x81] {
            set_byte(&mut req.snapshot, 3, 0, 55, marker);
            let read = describe(req.snapshot.clone(), None).unwrap();
            assert_eq!(read.slots[2].keyboard_support, SupportLevel::Unsupported);
            assert!(read.slots[2].assignments.iter().all(|assignment| {
                assignment.options.is_empty()
                    && assignment
                        .reason
                        .as_deref()
                        .is_some_and(|reason| reason.contains("байте 55"))
            }));
            assert!(plan(&req).is_err());
            assert!(plan_for_write(&req).is_err());
        }
    }
}

#[test]
fn gamepad_edit_without_reference_remains_supported() {
    let mut req = bootstrap_request();
    req.edits = vec![edit("P1", "pad:7"), edit("A", "pad:5")];
    assert_eq!(
        plan_for_write(&req).unwrap().preview.support,
        SupportLevel::Supported
    );
}

#[test]
fn bootstrap_rejects_invalid_edits() {
    let mut incomplete = bootstrap_request();
    incomplete.edits.pop();
    assert!(plan(&incomplete).is_err());
    for invalid in [
        edit("P4", "pad:4"),
        edit("P4", "key:0"),
        edit("P4", "key:13"),
        edit("P4", "key:09"),
        edit("LT", "key:12"),
        edit("P3", "key:12"),
    ] {
        let mut req = bootstrap_request();
        req.edits[3] = invalid;
        assert!(plan(&req).is_err(), "{:?}", req.edits);
    }
    for invalid in [edit("A", "key:9"), edit("A", "pad:5"), edit("A", "pad:4")] {
        let mut req = bootstrap_request();
        req.edits.push(invalid);
        assert!(plan(&req).is_err(), "{:?}", req.edits);
    }
    for slot in [1, 2] {
        let mut req = bootstrap_request();
        req.slot = slot;
        assert!(plan(&req).is_err());
    }
    let mut wire = serde_json::to_value(bootstrap_request()).unwrap();
    wire["layout"] = "shift".into();
    assert!(serde_json::from_value::<EditRequest>(wire).is_err());
}

#[test]
fn bootstrap_rejects_unrecognised_source_formats() {
    for (page, offset, value) in [
        (0, 53, 1),
        (0, 54, 3),
        (0, 17, 1),
        (0, 27, 1),
        (0, 0, 0x12),
        (1, 0, 0x00),
        (2, 0, 0x01),
        (3, 0, 0xff),
        (0, 1, 0x3a),
        (0, 4, 0x10),
        (0, 5, 0x20),
        (0, 16, 0x02),
    ] {
        let mut req = bootstrap_request();
        set_byte(&mut req.snapshot, 3, page, offset, value);
        assert!(plan(&req).is_err(), "page {page}, offset {offset}");
        let read = describe(req.snapshot, None).unwrap();
        assert_eq!(read.slots[2].keyboard_support, SupportLevel::Unsupported);
        assert!(
            read.slots[2].assignments[..4]
                .iter()
                .all(|a| a.options.iter().all(|o| !o.value.starts_with("key:")))
        );
    }
}

#[test]
fn bootstrap_rejects_noncanonical_snapshots() {
    let valid = bootstrap_request();
    let mut missing_slot = valid.clone();
    missing_slot.snapshot.pop();
    let mut missing_page = valid.clone();
    missing_page.snapshot[0].pages.pop();
    let mut length = valid.clone();
    length.snapshot[0].pages[2].hex.truncate(84);
    let mut hex = valid.clone();
    hex.snapshot[2].pages[0].hex.replace_range(..1, "z");
    let mut order = valid.clone();
    order.snapshot[2].pages.swap(1, 2);
    let mut duplicate = valid;
    duplicate.snapshot[2].pages[1].page_id = "24".into();
    for req in [missing_slot, missing_page, length, hex, order, duplicate] {
        assert!(plan(&req).is_err());
    }
}

#[test]
fn shift_keyboard_layout_is_not_a_writable_reference() {
    let mut req = bootstrap_request();
    req.snapshot[2].pages[1].hex = fixture()[0].pages[0].hex.clone();
    let read = describe(req.snapshot.clone(), None).unwrap();
    assert_eq!(read.slots[2].shift_assignments[0].current.value, "key:10");
    assert_eq!(
        read.slots[2].keyboard_support,
        SupportLevel::ExperimentalBootstrap
    );
    let preview = plan(&req).unwrap();
    assert_eq!(preview.expected[2].pages[1], req.snapshot[2].pages[1]);
    assert!(plan_for_write(&req).is_err());
}

#[test]
fn bootstrap_invariant_check_rejects_byte_drift_and_wrong_keys() {
    let req = bootstrap_request();
    let source = decode_snapshot(&req.snapshot).unwrap();
    let expected = plan(&req).unwrap().expected;
    let keys = [Some(9), Some(10), Some(8), Some(12)];
    for (slot, page, offset, value) in [
        (1, 0, 0, 0x10),
        (3, 1, 0, 0x12),
        (3, 1, 3, 0x06),
        (3, 0, 1, 0x3a),
        (3, 0, 5, 0x05),
    ] {
        let mut corrupt = expected.clone();
        set_byte(&mut corrupt, slot, page, offset, value);
        assert!(verify_bootstrap(&source, &corrupt, keys).is_err());
    }
}

#[test]
fn rejects_unsupported_or_ambiguous_edits() {
    for (slot, changes) in [
        (1, vec![edit("A", "pad:5")]),
        (2, vec![edit("A", "pad:5")]),
        (4, vec![edit("A", "pad:5")]),
        (3, vec![]),
        (3, vec![edit("A", "key:9")]),
        (3, vec![edit("P1", "key:9")]),
        (3, vec![edit("A", "pad:255")]),
        (3, vec![edit("LT", "pad:5")]),
        (3, vec![edit("A", "pad:4")]),
        (3, vec![edit("A", "pad:5"), edit("A", "pad:7")]),
        (3, vec![edit("A", "pad:05")]),
    ] {
        assert!(
            plan(&EditRequest {
                slot,
                snapshot: fixture(),
                edits: changes
            })
            .is_err()
        );
    }
}

#[test]
fn requires_canonical_page_order_size_and_encoding() {
    let req = request();
    let mut noncanonical = req.snapshot.clone();
    noncanonical[2].pages.swap(1, 2);
    assert!(decode_snapshot(&noncanonical).is_err());
    let mut uppercase = req.snapshot.clone();
    uppercase[0].pages[0].hex.make_ascii_uppercase();
    assert!(decode_snapshot(&uppercase).is_err());
    let mut truncated = req.snapshot;
    truncated[0].pages[0].hex.pop();
    assert!(decode_snapshot(&truncated).is_err());
}
