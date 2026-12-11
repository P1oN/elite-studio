use std::collections::BTreeMap;

use elite_profiles::{Edit, EditRequest, Preview, Snapshot, plan};
use serde::Deserialize;

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SourceFixture {
    #[default]
    Hardware,
    NoKeyboardReference,
}

#[derive(Deserialize)]
struct Scenario {
    name: String,
    #[serde(default)]
    source_fixture: SourceFixture,
    source_pages: BTreeMap<String, String>,
    edits: Vec<Edit>,
    expected_pages: BTreeMap<String, String>,
    preview: Preview,
}

fn replace_pages(snapshot: &Snapshot, mut replacements: BTreeMap<String, String>) -> Snapshot {
    let mut result = snapshot.clone();
    for page in result.iter_mut().flat_map(|profile| &mut profile.pages) {
        if let Some(bytes) = replacements.remove(&page.page_id) {
            page.hex = bytes;
        }
    }
    assert!(replacements.is_empty(), "fixture refers to an unknown page");
    result
}

// The migration oracle uses a simulated controller and the bootstrap oracle
// uses literal byte changes to a separate synthetic snapshot.
#[test]
fn plans_match_recorded_profile_bytes_and_changes() {
    let hardware =
        serde_json::from_str(include_str!("../../helper/testdata/profiles-before.json")).unwrap();
    let no_reference = serde_json::from_str(include_str!(
        "../../helper/testdata/profiles-no-keyboard-reference.json"
    ))
    .unwrap();
    let cases: Vec<Scenario> =
        serde_json::from_str(include_str!("../../helper/testdata/plans.json")).unwrap();
    for case in cases {
        let base = match case.source_fixture {
            SourceFixture::Hardware => &hardware,
            SourceFixture::NoKeyboardReference => &no_reference,
        };
        let source = replace_pages(base, case.source_pages);
        let expected = replace_pages(&source, case.expected_pages);
        let request = EditRequest {
            slot: 3,
            snapshot: source,
            edits: case.edits,
        };
        let result = plan(&request).unwrap();

        assert_eq!(result.preview, case.preview, "{} preview", case.name);
        assert_eq!(
            result.expected, expected,
            "{} readback across all three slots",
            case.name
        );
        let writable = elite_profiles::plan_for_write(&request);
        if result.preview.support != elite_profiles::SupportLevel::Supported {
            assert!(writable.is_err(), "{} must remain preview only", case.name);
            continue;
        }
        let expected_replacements: BTreeMap<_, _> = expected[2]
            .pages
            .iter()
            .map(|page| {
                let id = u8::from_str_radix(&page.page_id, 16).unwrap();
                (id, hex::decode(&page.hex).unwrap())
            })
            .collect();
        assert_eq!(
            writable.unwrap().pages,
            expected_replacements,
            "{} replacement pages",
            case.name
        );
    }
}
