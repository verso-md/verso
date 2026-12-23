//! Runs the shared re-anchoring fixture (`spec/fixtures/reanchor.json`) against
//! `verso_core::reanchor::reanchor`. The file is language-neutral so any other
//! implementation of spec §14 can check itself against the same cases. Offsets
//! are USVs, and non-ASCII text is written as JSON escapes.

use serde_json::Value;
use verso_core::objects::Anchor;
use verso_core::reanchor::{reanchor, AnchorState};

#[test]
fn reanchor_matches_shared_fixture() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../spec/fixtures/reanchor.json"
    );
    let f: Value =
        serde_json::from_str(&std::fs::read_to_string(path).expect("read fixture")).expect("parse");
    let cases = f["cases"].as_array().unwrap();
    assert!(!cases.is_empty());

    let mut ids = std::collections::HashSet::new();
    for c in cases {
        let id = c["id"].as_str().unwrap();
        assert!(ids.insert(id), "duplicate case id {id}");

        let original: Anchor = serde_json::from_value(c["anchor"].clone()).unwrap();
        let result = reanchor(&original, c["content"].as_str().unwrap(), "rev2");

        // An ORPHANED anchor is returned unchanged.
        let e = &c["expected"];
        let (state, anchor) = match e["state"].as_str().unwrap() {
            "ORPHANED" => (AnchorState::Orphaned, original),
            placed @ ("ATTACHED" | "STALE") => (
                if placed == "STALE" {
                    AnchorState::Stale
                } else {
                    AnchorState::Attached
                },
                Anchor {
                    rev: "rev2".to_string(),
                    start: e["start"].as_u64().unwrap() as usize,
                    end: e["end"].as_u64().unwrap() as usize,
                    exact: original.exact,
                    prefix: e["prefix"].as_str().unwrap().to_string(),
                    suffix: e["suffix"].as_str().unwrap().to_string(),
                },
            ),
            other => panic!("{id}: unknown state {other}"),
        };
        assert_eq!(result.state, state, "{id}: state");
        assert_eq!(
            serde_json::to_value(&result.anchor).unwrap(),
            serde_json::to_value(&anchor).unwrap(),
            "{id}: anchor"
        );
    }
}
