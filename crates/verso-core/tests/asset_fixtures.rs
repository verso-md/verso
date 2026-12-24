//! Runs the shared fixture for asset references (`spec/fixtures/assets.json`,
//! spec §23.3) against `verso_core::assets::references`. The web UI's tests load
//! the same file (`ui/src/lib/assetFixtures.test.ts`), to check that it shows
//! the images that a commit records.

use proptest::prelude::*;
use serde_json::Value;
use verso_core::assets::{references, Scope};
use verso_core::canon::canonicalize;
use verso_core::objects::AssetEntry;

fn strings(value: &Value) -> Vec<String> {
    let values = value.as_array().expect("an array").iter();
    values.map(|v| v.as_str().unwrap().to_string()).collect()
}

#[test]
fn references_match_shared_fixture() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../spec/fixtures/assets.json"
    );
    let fixture: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let mut ids = std::collections::HashSet::new();
    for case in cases {
        let id = case["id"].as_str().unwrap();
        assert!(ids.insert(id), "duplicate case id {id}");
        let content = case["content"].as_str().unwrap();
        assert_eq!(canonicalize(content), content, "{id}: not canonical");

        let head: Vec<AssetEntry> = case
            .get("headPaths")
            .map_or(Vec::new(), strings)
            .into_iter()
            .map(|path| AssetEntry {
                path,
                hash: String::new(),
                size: 0,
            })
            .collect();
        let scope = Scope::new(&strings(&case["assetsDirs"]), &head);
        let refs = references(content);
        let paths: Vec<&str> = refs.within(&scope).map(|(path, _)| path).collect();
        assert_eq!(paths, strings(&case["expected"]["paths"]), "{id}");
        check_offsets(content);
    }
}

/// Each reference has to be where its offset says: `verso validate` slices the
/// text there to count lines.
fn check_offsets(content: &str) {
    for (path, reference) in references(content).iter() {
        let at = content.get(reference.offset..).unwrap_or_default();
        assert!(
            at.starts_with("![") || at.starts_with('<'),
            "{path}: {at:?}"
        );
    }
}

proptest! {
    #[test]
    fn offsets_are_where_references_begin(
        parts in prop::collection::vec(prop::sample::select(vec![
            "![a](assets/a.png)", "![b][r]", "[r]: assets/r.png", "<img src=\"assets/b.png\">",
            "<img\n", "src='assets/c.png'>", "<div>", "<!--", "-->", "<script>", "</script>",
            "> ", "- ", "1. ", "\n", "\n\n", "\t", "    ", "---\n", "[^1]: ", "| a |\n|---|\n", "|",
            "`", "```", "\\", "é", "\0", "&amp;", "x", "![c[^1]](assets/f.png)", "[^1]", "[^é\\]]: ",
        ]), 0..14)
    ) {
        check_offsets(&parts.concat());
    }
}
