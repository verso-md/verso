//! Runs the shared cases for canonicalization, IDs, merging and merge bases
//! (`spec/fixtures/`, see the README there) against `verso_core`.
//!
//! The expected values come from the spec, not from this crate. If a case fails, either
//! the code or the spec is wrong: don't copy the new output into the file.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde_json::Value;
use verso_core::canon::{canonicalize, content_hash};
use verso_core::graph::merge_base_with;
use verso_core::merge::{three_way_merge_with_auto_resolve, AutoResolveStats};
use verso_core::objects::{
    compute_agent_contributor_id, compute_comment_id, compute_contributor_id,
    compute_suggestion_id, Anchor, AssetEntry, Revision,
};
use verso_core::store::Store;

/// Read a file and check that it has these lists of cases, and no others that a test
/// would miss.
fn load(name: &str, lists: &[&str]) -> Value {
    let path = format!(
        "{}/../../spec/fixtures/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let fixture: Value =
        serde_json::from_str(&std::fs::read_to_string(path).expect("read fixture")).expect("parse");
    assert_eq!(fixture["specVersion"], "1.0");
    assert!(fixture["fixtureSetVersion"].is_u64());

    let fields = fixture.as_object().unwrap();
    assert_eq!(fields.len(), lists.len() + 2, "{name}: unknown list");
    let mut ids = HashSet::new();
    for case in lists.iter().flat_map(|list| cases(&fixture, list)) {
        let id = s(case, "id");
        assert!(ids.insert(id), "duplicate case id {id}");
        assert!(!s(case, "section").is_empty() && !s(case, "description").is_empty());
    }
    fixture
}

fn cases<'a>(fixture: &'a Value, list: &str) -> &'a [Value] {
    let cases = fixture[list].as_array().expect("a list of cases");
    assert!(!cases.is_empty());
    cases
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key]
        .as_str()
        .unwrap_or_else(|| panic!("missing string field {key} in {v}"))
}

/// A string field that has to be there, but can be `null`.
fn optional<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    match v.get(key).unwrap_or_else(|| panic!("missing field {key}")) {
        Value::Null => None,
        _ => Some(s(v, key)),
    }
}

fn strings(v: &Value) -> Vec<String> {
    let values = v.as_array().expect("an array").iter();
    values.map(|v| v.as_str().unwrap().to_string()).collect()
}

/// The text in `key`, checked against the bytes in `<key>HexUtf8`.
fn text<'a>(id: &str, v: &'a Value, key: &str) -> &'a str {
    let text = s(v, key);
    let bytes = hex::decode(s(v, &format!("{key}HexUtf8"))).unwrap();
    assert_eq!(text.as_bytes(), bytes, "{id}: `{key}` and its bytes differ");
    text
}

/// A directory that didn't exist before: one with the same name can be left from a run
/// that failed.
fn new_temp_dir() -> std::path::PathBuf {
    let base = std::env::temp_dir();
    for n in 0.. {
        let dir = base.join(format!("verso_conformance_{}_{n}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            result => {
                result.unwrap();
                return dir;
            }
        }
    }
    unreachable!()
}

#[test]
fn canonicalization() {
    let dir = new_temp_dir();
    let store = Store::init(&dir, "document").unwrap();
    for case in cases(&load("canonicalization", &["cases"]), "cases") {
        let id = s(case, "id");
        let expected = &case["expected"];
        let input = String::from_utf8(hex::decode(s(case, "inputHex")).unwrap());
        if let Some(error) = expected.get("error") {
            // `canonicalize` takes a `&str`, so such input stops where the file is read.
            assert_eq!(error, "invalid-utf8", "{id}");
            assert!(input.is_err(), "{id}: valid UTF-8");
            std::fs::write(store.working_copy_path(), input.unwrap_err().as_bytes()).unwrap();
            assert!(store.read_working_copy().is_err(), "{id}");
            assert!(store.read_working_copy_if_exists().is_err(), "{id}");
            continue;
        }
        let input = input.unwrap_or_else(|e| panic!("{id}: {e}"));
        assert_eq!(input, s(case, "input"), "{id}: `input` and its bytes");

        let content = text(id, expected, "content");
        assert_eq!(canonicalize(&input), content, "{id}");
        assert_eq!(canonicalize(content), content, "{id}: again");
        assert_eq!(content_hash(content), s(expected, "contentHash"), "{id}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn revision_ids() {
    for case in cases(&load("revision-ids", &["cases"]), "cases") {
        let id = s(case, "id");
        let expected = &case["expected"];
        let hash = s(case, "contentHash");
        // One example in the spec has only the hash.
        if case.get("content").is_some() {
            let content = s(case, "content");
            assert_eq!(canonicalize(content), content, "{id}: not canonical");
            assert_eq!(content_hash(content), hash, "{id}");
        }
        let parents = strings(&case["parents"]);
        let (contributor, message) = (s(case, "contributor"), optional(case, "message"));
        let assets: Vec<AssetEntry> = serde_json::from_value(case["assets"].clone()).unwrap();

        let preimage = Revision::build_preimage(&parents, contributor, message, hash, &assets);
        assert_eq!(preimage, text(id, expected, "preimage"), "{id}");
        let rev_id = Revision::compute_id(&parents, contributor, message, hash, &assets);
        assert_eq!(rev_id, s(expected, "revId"), "{id}");

        // Reading the stored object gives the same revision, and so the same ID.
        let stored = format!("{preimage}created-at:2026-01-01T00:00:00Z\n");
        let read = Revision::from_storage_format_strict(&stored).unwrap();
        assert_eq!(read.rev_id, rev_id, "{id}: read back");
        assert_eq!(read.message.as_deref(), message, "{id}: read back");
    }
}

/// Check a 16-character ID. The functions don't return the preimage, so this checks that
/// the ID is the hash of the one in the case.
fn check_id(case: &Value, actual: &str) {
    let id = s(case, "id");
    let expected = &case["expected"];
    let hash = content_hash(text(id, expected, "preimage"));
    assert_eq!(&hash[..16], s(expected, "id"), "{id}: hash of the preimage");
    assert_eq!(actual, s(expected, "id"), "{id}");
}

fn anchor(case: &Value) -> Option<Anchor> {
    let anchor = case.get("anchor").expect("an anchor or null");
    let offset = |key: &str| anchor[key].as_u64().unwrap() as usize;
    (!anchor.is_null()).then(|| Anchor {
        rev: s(anchor, "rev").to_string(),
        start: offset("start"),
        end: offset("end"),
        exact: String::new(),
        prefix: String::new(),
        suffix: String::new(),
    })
}

#[test]
fn comment_suggestion_and_contributor_ids() {
    let fixture = load(
        "object-ids",
        &["commentCases", "suggestionCases", "contributorCases"],
    );
    for case in cases(&fixture, "commentCases") {
        let id = compute_comment_id(
            s(case, "contributor"),
            s(case, "createdAt"),
            s(case, "body"),
            optional(case, "parentCommentId"),
            anchor(case).as_ref(),
        );
        check_id(case, &id);
    }
    for case in cases(&fixture, "suggestionCases") {
        let id = compute_suggestion_id(
            s(case, "contributor"),
            s(case, "createdAt"),
            s(case, "replacement"),
            &anchor(case).expect("a suggestion has an anchor"),
        );
        check_id(case, &id);
    }
    for case in cases(&fixture, "contributorCases") {
        let email = s(case, "email");
        let id = match optional(case, "agent") {
            Some(agent) => compute_agent_contributor_id(email, agent),
            None => compute_contributor_id(email),
        };
        check_id(case, &id);
    }
}

/// The revision that loses by spec §8.3.5: the earlier one, or at the same time the one
/// with the larger ID.
fn lww_loser(case: &Value) -> &str {
    let key = |side: &str| {
        let created_at: DateTime<Utc> = s(&case[side], "createdAt").parse().unwrap();
        (created_at, std::cmp::Reverse(s(&case[side], "rev")))
    };
    let (left, right) = (key("left"), key("right"));
    left.min(right).1 .0
}

/// Merge `left` and `right`, also the other way round (spec §8.4), and compare the text
/// and what was resolved.
fn check_merge(case: &Value, base: &str, left: &str, right: &str, merged: &str) {
    let id = s(case, "id");
    let count = |key: &str| {
        let count = case["expected"]["resolutions"][key].as_u64();
        count.unwrap_or_else(|| panic!("{id}: missing count {key}")) as usize
    };
    let auto_resolve = case["autoResolve"].as_bool().unwrap();
    let left = (left, &case["left"]);
    let right = (right, &case["right"]);
    for (order, (a, a_rev), (b, b_rev)) in [("", left, right), (" swapped", right, left)] {
        let (output, stats) = three_way_merge_with_auto_resolve(
            base,
            a,
            b,
            s(a_rev, "rev"),
            s(b_rev, "rev"),
            s(a_rev, "createdAt"),
            s(b_rev, "createdAt"),
            auto_resolve,
        );
        // Not `assert_eq!`, which would print all of a generated text.
        assert!(
            output == merged,
            "{id}{order}: got {:?}",
            output.chars().take(300).collect::<String>()
        );
        let expected = AutoResolveStats {
            keep_both: count("keepBoth"),
            whitespace: count("whitespace"),
            sub_line: count("subLine"),
            superset: count("superset"),
            lww: count("lww"),
            lww_loser: (count("lww") > 0).then(|| lww_loser(case).to_string()),
            // The cases for the cap (§8.2.1) have no other conflicts.
            whole_document: s(case, "section") == "8.2.1" && count("lww") > 0,
        };
        assert_eq!(stats, expected, "{id}{order}");
    }
}

/// The text of a generated case.
fn generate(id: &str, v: &Value) -> String {
    let mut out = String::new();
    for run in v["runs"].as_array().expect("a list of runs") {
        if run.get("text").is_some() {
            out.push_str(s(run, "text"));
            continue;
        }
        for i in run["from"].as_u64().unwrap()..run["to"].as_u64().unwrap() {
            out.push_str(&format!("{}{i}\n", s(run, "prefix")));
        }
    }
    assert_eq!(content_hash(&out), s(v, "contentHash"), "{id}: text");
    out
}

#[test]
fn merge() {
    let fixture = load("merge", &["cases", "generatedCases"]);
    for case in cases(&fixture, "cases") {
        let part = |key: &str| text(s(case, "id"), &case[key], "content");
        check_merge(
            case,
            part("base"),
            part("left"),
            part("right"),
            part("expected"),
        );
    }
    for case in cases(&fixture, "generatedCases") {
        let part = |key: &str| generate(s(case, "id"), &case[key]);
        check_merge(
            case,
            &part("base"),
            &part("left"),
            &part("right"),
            &part("expected"),
        );
    }
}

type Graph = HashMap<String, Vec<String>>;

/// `id` and its ancestors, or `None` if one of them is missing.
fn ancestors(graph: &Graph, id: &str) -> Option<HashSet<String>> {
    let mut found = HashSet::from([id.to_string()]);
    for parent in graph.get(id)? {
        found.extend(ancestors(graph, parent)?);
    }
    Some(found)
}

/// The lowest common ancestors, sorted, literally as spec §9.2 defines them.
fn lowest_common_ancestors(graph: &Graph, a: &str, b: &str) -> Option<Vec<String>> {
    let (of_a, of_b) = (ancestors(graph, a)?, ancestors(graph, b)?);
    let common: Vec<&String> = of_a.intersection(&of_b).collect();
    let is_lowest = |x: &String| {
        let mut others = common.iter().filter(|y| **y != x);
        !others.any(|y| ancestors(graph, y).unwrap().contains(x))
    };
    let lowest = common.iter().filter(|x| is_lowest(x));
    let mut lowest: Vec<String> = lowest.map(|x| x.to_string()).collect();
    lowest.sort();
    Some(lowest)
}

#[test]
fn merge_base() {
    for case in cases(&load("merge-base", &["cases"]), "cases") {
        let id = s(case, "id");
        let expected = &case["expected"];
        let revisions = case["revisions"].as_array().unwrap().iter();
        let graph: Graph = revisions
            .map(|r| (s(r, "id").to_string(), strings(&r["parents"])))
            .collect();
        let (a, b) = (s(case, "a"), s(case, "b"));
        for (a, b) in [(a, b), (b, a)] {
            let lcas = lowest_common_ancestors(&graph, a, b);
            let base = merge_base_with(a, b, |id| graph.get(id).cloned().ok_or(()));
            if let Some(error) = expected.get("error") {
                assert_eq!(error, "missing-revision", "{id}");
                assert_eq!(lcas, None, "{id}");
                assert_eq!(base, Err(()), "{id}");
                continue;
            }
            assert_eq!(lcas, Some(strings(&expected["lcas"])), "{id}");
            let expected = optional(expected, "mergeBase").map(str::to_string);
            assert_eq!(base, Ok(expected), "{id}");
        }
    }
}
