use std::collections::BTreeMap;

use elite_profiles::{Edit, EditRequest, Preview, Snapshot, plan};
use serde::Deserialize;

#[derive(Deserialize)]
struct Scenario {
    name: String,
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

// These expected bytes were recorded by applying the edits to the migration
// reference on a simulated controller. No production encoder builds the oracle.
#[test]
fn plans_match_recorded_profile_bytes_and_changes() {
    let base =
        serde_json::from_str(include_str!("../../helper/testdata/profiles-before.json")).unwrap();
    let cases: Vec<Scenario> =
        serde_json::from_str(include_str!("../../helper/testdata/plans.json")).unwrap();
    for case in cases {
        let source = replace_pages(&base, case.source_pages);
        let expected = replace_pages(&source, case.expected_pages);
        let result = plan(&EditRequest {
            slot: 3,
            snapshot: source,
            edits: case.edits,
        })
        .unwrap();

        assert_eq!(result.preview, case.preview, "{} preview", case.name);
        assert_eq!(
            result.expected, expected,
            "{} readback across all three slots",
            case.name
        );
        let expected_writes: BTreeMap<_, _> = expected[2]
            .pages
            .iter()
            .map(|page| {
                let id = u8::from_str_radix(&page.page_id, 16).unwrap();
                (id, hex::decode(&page.hex).unwrap())
            })
            .collect();
        assert_eq!(
            result.pages, expected_writes,
            "{} USB write pages",
            case.name
        );
    }
}
