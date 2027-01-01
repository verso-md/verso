//! Runs the shared re-anchoring fixture (`spec/fixtures/reanchor.json`) against
//! `verso_core::reanchor`. The file is language-neutral so any other
//! implementation of spec §14 can check itself against the same cases. Offsets
//! are USVs, and non-ASCII text is written as JSON escapes.
//!
//! Each of `cases` is one anchor and one new text, with the match that is found. Each of
//! `commitCases` is a comment or suggestion and several texts, committed one after another,
//! with the anchor that is stored after each (§14.9). Each of `historyCases` is one in a
//! history of revisions that come all at once, with the anchor that is stored then (§14.10).

use serde_json::{json, Value};
use verso_core::follow::follow;
use verso_core::objects::Anchor;
use verso_core::reanchor::{reanchor, reanchor_all_comments, AnchorState};

fn fixture() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../spec/fixtures/reanchor.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("read fixture")).expect("parse")
}

#[test]
fn reanchor_matches_shared_fixture() {
    let f = fixture();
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

/// The comment or suggestion of the case `c`, in `state`.
fn record(c: &Value, state: &str) -> Value {
    let status = match c["type"].as_str().unwrap() {
        "comment" => "active",
        "suggestion" => "pending",
        other => panic!("{}: unknown type {other}", c["id"]),
    };
    json!({
        "id": "a", "type": c["type"], "status": status, "anchor": c["anchor"],
        "anchor_state": state, "last_modified": "2026-01-01T00:00:00Z",
    })
}

#[test]
fn stored_anchors_match_shared_fixture() {
    let f = fixture();
    let cases = f["commitCases"].as_array().unwrap();
    assert!(!cases.is_empty());

    let mut ids = std::collections::HashSet::new();
    for c in cases {
        let id = c["id"].as_str().unwrap();
        assert!(ids.insert(id), "duplicate case id {id}");
        let mut record = record(c, "attached");
        for commit in c["commits"].as_array().unwrap() {
            let rev = commit["rev"].as_str().unwrap();
            let content = commit["content"].as_str().unwrap();
            let mut expected = record.clone();
            expected["anchor"] = commit["expected"]["anchor"].clone();
            let state = commit["expected"]["state"].as_str().unwrap();
            expected["anchor_state"] = state.to_lowercase().into();

            let records = std::slice::from_ref(&record);
            let mut updates = reanchor_all_comments(records, content, rev);
            // Nothing is written if nothing changes.
            assert_eq!(updates.is_empty(), expected == record, "{id}, {rev}");
            if let Some((updated, _)) = updates.pop() {
                record = updated;
            }
            assert_eq!(record, expected, "{id}, {rev}");
        }
    }
}

#[test]
fn anchors_after_several_revisions_match_shared_fixture() {
    let f = fixture();
    let cases = f["historyCases"].as_array().unwrap();
    assert!(!cases.is_empty());

    let mut ids = std::collections::HashSet::new();
    for c in cases {
        let id = c["id"].as_str().unwrap();
        assert!(ids.insert(id), "duplicate case id {id}");
        let record = record(c, &c["state"].as_str().unwrap().to_lowercase());
        let revisions = c["revisions"].as_array().unwrap();
        let find = |rev: &str| revisions.iter().find(|r| r["rev"] == rev);
        let content = |rev: &str| Some(find(rev)?["content"].as_str().unwrap().to_string());
        let parents = |rev: &str| {
            let parents = find(rev)?["parents"].as_array().unwrap();
            Some(
                parents
                    .iter()
                    .map(|p| p.as_str().unwrap().to_string())
                    .collect(),
            )
        };
        let head = c["head"].as_str().unwrap();
        let head_text = content(head).unwrap();
        let mut expected = record.clone();
        expected["anchor"] = c["expected"]["anchor"].clone();
        let state = c["expected"]["state"].as_str().unwrap();
        expected["anchor_state"] = state.to_lowercase().into();

        // It doesn't matter which HEAD there was before, since the record is new.
        let records = std::slice::from_ref(&record);
        let old_heads = revisions.iter().map(|r| r["rev"].as_str());
        for old_head in old_heads.chain([None]) {
            let head = (head, head_text.as_str());
            let mut updates = follow(records, old_head, |_| true, head, parents, content);
            assert_eq!(updates.is_empty(), expected == record, "{id}, {old_head:?}");
            let now = updates.pop().map_or(record.clone(), |(updated, _)| updated);
            assert_eq!(now, expected, "{id}, {old_head:?}");
        }
    }
}
