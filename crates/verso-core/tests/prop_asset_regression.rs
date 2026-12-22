//! Regression guard: a revision with an empty asset list MUST
//! produce the same preimage (and therefore rev_id) as one
//! written before asset lines existed, for every combination of parents/contributor/
//! message/content-hash. This is the compatibility guarantee for every
//! revision ID that exists today.

use proptest::prelude::*;

use verso_core::objects::Revision;

fn old_format_preimage(
    parents: &[String],
    contributor: &str,
    message: Option<&str>,
    content_hash: &str,
) -> String {
    let mut preimage = String::new();
    preimage.push_str("verso-rev-v1\n");
    let mut sorted_parents = parents.to_vec();
    sorted_parents.sort();
    for p in &sorted_parents {
        preimage.push_str(&format!("parent:{}\n", p));
    }
    preimage.push_str(&format!("contributor:{}\n", contributor));
    if let Some(msg) = message {
        let escaped = msg.replace('\\', "\\\\").replace('\n', "\\n");
        preimage.push_str(&format!("message:{}\n", escaped));
    }
    preimage.push_str(&format!("content-hash:{}\n", content_hash));
    preimage
}

fn arb_rev_fields() -> impl Strategy<Value = (Vec<String>, String, Option<String>, String)> {
    (
        prop::collection::vec("[a-f0-9]{8}", 0..3),
        "[a-z0-9]{16}",
        prop::option::of("[\\PC]{0,20}"),
        "[a-f0-9]{8,64}",
    )
}

proptest! {
    #[test]
    fn empty_asset_list_preserves_pre_assets_preimage(
        (parents, contributor, message, content_hash) in arb_rev_fields()
    ) {
        let expected = old_format_preimage(&parents, &contributor, message.as_deref(), &content_hash);
        let actual = Revision::build_preimage(&parents, &contributor, message.as_deref(), &content_hash, &[]);
        prop_assert_eq!(actual, expected);
    }
}
