//! Smoke test proving the proptest harness and shared generators run under
//! `just check`. The actual spec properties land in follow-up issues; this
//! file only asserts the generators produce well-formed values.

mod common;

use common::{arb_dag, arb_markdown, arb_store, arb_three_way};
use proptest::prelude::*;
use verso_core::canon::canonicalize;
use verso_core::objects::Revision;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(20))]

    #[test]
    fn smoke_arb_markdown_canonicalizes_without_panic(doc in arb_markdown()) {
        let canonical = canonicalize(&doc);
        prop_assert!(canonical.ends_with('\n'));
        // Canonicalization is idempotent.
        prop_assert_eq!(canonicalize(&canonical), canonical);
    }

    #[test]
    fn smoke_arb_dag_has_valid_structure(dag in arb_dag()) {
        for (i, rev) in dag.iter().enumerate() {
            prop_assert!(rev.parents.len() <= 2);

            let mut sorted_parents = rev.parents.clone();
            sorted_parents.sort();
            prop_assert_eq!(&rev.parents, &sorted_parents);

            // Every parent must reference a strictly earlier node.
            for parent in &rev.parents {
                prop_assert!(dag[..i].iter().any(|earlier| &earlier.rev_id == parent));
            }

            // rev_id must be a real hash of this revision's own fields.
            let recomputed = Revision::compute_id(
                &rev.parents,
                &rev.contributor,
                rev.message.as_deref(),
                &rev.content_hash,
                &rev.assets,
            );
            prop_assert_eq!(&rev.rev_id, &recomputed);
        }
    }

    #[test]
    fn smoke_arb_three_way_produces_related_documents((base, left, right) in arb_three_way()) {
        prop_assert!(base.ends_with('\n'));
        prop_assert!(left.ends_with('\n'));
        prop_assert!(right.ends_with('\n'));
    }
}

proptest! {
    // Each case does real filesystem I/O (arb_store creates a temp-dir-backed
    // Store), so keep the case count small.
    #![proptest_config(ProptestConfig::with_cases(8))]

    #[test]
    fn smoke_arb_store_round_trips_revisions(store in arb_store()) {
        let objects_dir = store.verso_dir().join("objects");
        let entries = std::fs::read_dir(&objects_dir).unwrap();
        for entry in entries {
            let name = entry.unwrap().file_name().into_string().unwrap();
            let rev = store.read_revision(&name).unwrap();
            prop_assert_eq!(rev.rev_id, name);
        }
    }
}
