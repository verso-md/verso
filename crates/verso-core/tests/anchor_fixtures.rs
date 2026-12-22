//! Runs the shared anchor fixture (`spec/fixtures/anchors.json`) against
//! `verso_core::anchor::build_anchor`. The TypeScript side loads the same file
//! (`ui/src/lib/anchorFixtures.test.ts`), so the two implementations cannot
//! drift apart. The `*HexUtf8` fields are normative; the readable fields must
//! match them.

use serde_json::Value;
use verso_core::anchor::build_anchor;

fn load() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../spec/fixtures/anchors.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("read fixture")).expect("parse")
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str()
        .unwrap_or_else(|| panic!("missing string field {k}"))
}

fn u(v: &Value, k: &str) -> usize {
    v[k].as_u64()
        .unwrap_or_else(|| panic!("missing number field {k}")) as usize
}

/// Assert `readable` is exactly the UTF-8 bytes spelled by `hex_field`.
fn check_hex(id: &str, obj: &Value, field: &str) {
    let hex_field = format!("{field}HexUtf8");
    let bytes = hex::decode(s(obj, &hex_field)).unwrap();
    assert_eq!(
        s(obj, field).as_bytes(),
        &bytes[..],
        "{id}: `{field}` does not match `{hex_field}`"
    );
}

#[test]
fn fixture_is_self_consistent() {
    let f = load();
    let cases = f["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let mut ids = std::collections::HashSet::new();
    for c in cases {
        let id = s(c, "id");
        assert!(ids.insert(id), "duplicate case id {id}");
        check_hex(id, c, "content");
        for field in ["exact", "prefix", "suffix"] {
            check_hex(id, &c["expected"], field);
        }
    }
}

#[test]
fn build_anchor_matches_shared_fixture() {
    let f = load();
    for c in f["cases"].as_array().unwrap() {
        let id = s(c, "id");
        let e = &c["expected"];
        let a = build_anchor(s(c, "content"), s(e, "rev"), u(c, "start"), u(c, "end"));
        assert_eq!(a.start, u(e, "start"), "{id}: start");
        assert_eq!(a.end, u(e, "end"), "{id}: end");
        assert_eq!(a.exact, s(e, "exact"), "{id}: exact");
        assert_eq!(a.prefix, s(e, "prefix"), "{id}: prefix");
        assert_eq!(a.suffix, s(e, "suffix"), "{id}: suffix");
    }
}
