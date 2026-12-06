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
    assert!(plan(&req).is_err());
    let result = describe(req.snapshot, None).unwrap();
    assert!(result.slots[0].assignments[0].options.is_empty());
    assert!(result.slots[1].assignments[0].options.is_empty());
    assert_eq!(
        result.slots[2].assignments[0].keyboard_reason.as_deref(),
        Some(NO_REFERENCE_REASON)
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
