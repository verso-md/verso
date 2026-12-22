//! Property tests for revision DAG invariants (spec §7.2, §7.4, §24.1) and
//! rev_id determinism (§4.1.1, §F.6).

mod common;

use std::collections::{HashMap, HashSet};

use common::{arb_dag, arb_store};
use proptest::prelude::*;
use verso_core::canon::{canonicalize, content_hash};
use verso_core::objects::{AssetEntry, Revision};
use verso_core::store::Store;

fn rid(rev: &Revision) -> String {
    Revision::compute_id(
        &rev.parents,
        &rev.contributor,
        rev.message.as_deref(),
        &rev.content_hash,
        &rev.assets,
    )
}

fn temp_store() -> (std::path::PathBuf, Store) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "verso_prop_dag_{}_{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::init(&dir, "document").unwrap();
    (dir, store)
}

/// Build a revision with a real computed `rev_id` over the given (possibly
/// invalid) parent list.
fn make_rev(parents: Vec<String>, content: &str) -> Revision {
    let hash = content_hash(content);
    let rev_id = Revision::compute_id(&parents, "c0ffee0000000000", None, &hash, &[]);
    Revision {
        rev_id,
        parents,
        contributor: "c0ffee0000000000".into(),
        message: None,
        content_hash: hash,
        assets: vec![],
        created_at: "2024-01-01T00:00:00Z".into(),
        session: None,
    }
}

fn hex64() -> impl Strategy<Value = String> {
    "[0-9a-f]{64}"
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// §7.4 items 1-5, §24.1 item 3, §7.2 sort order.
    #[test]
    fn structural_invariants(dag in arb_dag()) {
        for rev in &dag {
            prop_assert!(!rev.parents.contains(&rev.rev_id));
            let uniq: HashSet<_> = rev.parents.iter().collect();
            prop_assert_eq!(uniq.len(), rev.parents.len());
            prop_assert!(rev.parents.len() <= 2);
            prop_assert!(rev.parents.windows(2).all(|w| w[0].as_bytes() < w[1].as_bytes()));
            prop_assert!(rev.validate_parents().is_ok());
        }
    }

    /// §7.4 / §24.1 acyclicity.
    ///
    /// This holds by content-addressing, not by the §7.4 runtime checks:
    /// `compute_id` hashes the parent list, so a revision can only name
    /// parents whose ids already exist, and a cycle would require knowing a
    /// rev_id before computing it (a SHA-256 fixed point). The runtime checks
    /// matter only for ids *supplied* by sync or bundles, not computed.
    #[test]
    fn graph_is_acyclic(dag in arb_dag()) {
        // Kahn's algorithm over the parent edges; every node must drain.
        let ids: HashSet<&str> = dag.iter().map(|r| r.rev_id.as_str()).collect();
        let mut pending: HashMap<&str, usize> = dag
            .iter()
            .map(|r| (r.rev_id.as_str(), r.parents.iter().filter(|p| ids.contains(p.as_str())).count()))
            .collect();
        let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
        for r in &dag {
            for p in &r.parents {
                children.entry(p.as_str()).or_default().push(r.rev_id.as_str());
            }
        }
        let mut ready: Vec<&str> = pending.iter().filter(|(_, n)| **n == 0).map(|(k, _)| *k).collect();
        let mut drained = 0;
        while let Some(n) = ready.pop() {
            drained += 1;
            for c in children.get(n).into_iter().flatten() {
                let e = pending.get_mut(c).unwrap();
                *e -= 1;
                if *e == 0 { ready.push(c); }
            }
        }
        prop_assert_eq!(drained, ids.len());
    }

    /// §4.1.1: same inputs ⇒ same id, regardless of input parent order;
    /// §7.4 DAGs round-trip through the store.
    #[test]
    fn id_determinism_and_store_roundtrip(store in arb_store(), dag in arb_dag()) {
        for rev in &dag {
            prop_assert_eq!(&rid(rev), &rev.rev_id);
            let mut rev_parents = rev.parents.clone();
            rev_parents.reverse();
            let again = Revision::compute_id(&rev_parents, &rev.contributor, rev.message.as_deref(), &rev.content_hash, &rev.assets);
            prop_assert_eq!(&again, &rev.rev_id);
            store.store_revision(rev).unwrap();
            let read = store.read_revision(&rev.rev_id).unwrap();
            prop_assert_eq!(&read.rev_id, &rev.rev_id);
            prop_assert_eq!(&read.parents, &rev.parents);
        }
    }

    /// §4.1.1: changing any hashed field changes the id.
    #[test]
    fn hashed_fields_change_id(dag in arb_dag(), other in hex64(), extra in "[a-z]{1,8}") {
        for rev in &dag {
            let base = &rev.rev_id;
            let c = Revision::compute_id(&rev.parents, "deadbeef00000000", rev.message.as_deref(), &rev.content_hash, &rev.assets);
            prop_assert_ne!(&c, base);
            let m = format!("{}{}", rev.message.clone().unwrap_or_default(), extra);
            let c = Revision::compute_id(&rev.parents, &rev.contributor, Some(&m), &rev.content_hash, &rev.assets);
            prop_assert_ne!(&c, base);
            let c = Revision::compute_id(&rev.parents, &rev.contributor, rev.message.as_deref(), &other, &rev.assets);
            prop_assert_ne!(&c, base);
            let mut ps = rev.parents.clone();
            if !ps.contains(&other) { ps.push(other.clone()); ps.sort(); }
            let c = Revision::compute_id(&ps, &rev.contributor, rev.message.as_deref(), &rev.content_hash, &rev.assets);
            if ps != rev.parents { prop_assert_ne!(&c, base); }
            let assets = vec![AssetEntry { path: "a.png".into(), hash: other.clone(), size: 1 }];
            let c = Revision::compute_id(&rev.parents, &rev.contributor, rev.message.as_deref(), &rev.content_hash, &assets);
            prop_assert_ne!(&c, base);
        }
    }

    /// §F.6: `created_at` is excluded from the hash. Two revisions differing
    /// only in `created_at` share a rev_id (this is what makes the §8.3.5 LWW
    /// rule coherent), including after a storage round-trip.
    #[test]
    fn created_at_excluded_from_id(dag in arb_dag(), ts in "20[0-9]{2}-0[1-9]-1[0-9]T0[0-9]:00:00Z") {
        for rev in &dag {
            let mut later = rev.clone();
            later.created_at = ts.clone();
            prop_assert_eq!(rid(&later), rev.rev_id.clone());
            let parsed = Revision::from_storage_format(&later.to_storage_format()).unwrap();
            prop_assert_eq!(&parsed.rev_id, &rev.rev_id);
            prop_assert_eq!(&parsed.created_at, &ts);
        }
    }

    // Note: `store_object` alone would also fail for these (its SHA-256 fallback
    // can't match), so each test also asserts the parser's own spec-citing error.

    /// §7.4 item 1: more than 2 parents is rejected on the write path.
    #[test]
    fn rejects_too_many_parents(mut ps in prop::collection::vec(hex64(), 3..6)) {
        ps.sort();
        ps.dedup();
        prop_assume!(ps.len() >= 3);
        let rev = make_rev(ps, "x\n");
        let (dir, store) = temp_store();
        let r = store.store_revision(&rev);
        let text_for_parse = rev.to_storage_format();
        let raw = store.store_object(&rev.rev_id, text_for_parse.as_bytes());
        let _ = std::fs::remove_dir_all(dir);
        prop_assert!(r.as_ref().unwrap_err().to_string().contains("at most 2"), "{:?}", r);
        prop_assert!(raw.is_err());
        prop_assert!(Revision::from_storage_format_strict(&text_for_parse).unwrap_err().to_string().contains("spec 7."));
    }

    /// §7.4 item 2: duplicate parents are rejected on the write path.
    #[test]
    fn rejects_duplicate_parents(p in hex64()) {
        let rev = make_rev(vec![p.clone(), p], "x\n");
        let (dir, store) = temp_store();
        let r = store.store_revision(&rev);
        let text_for_parse = rev.to_storage_format();
        let raw = store.store_object(&rev.rev_id, text_for_parse.as_bytes());
        let _ = std::fs::remove_dir_all(dir);
        prop_assert!(r.as_ref().unwrap_err().to_string().contains("duplicate parent"), "{:?}", r);
        prop_assert!(raw.is_err());
        prop_assert!(Revision::from_storage_format_strict(&text_for_parse).unwrap_err().to_string().contains("spec 7."));
    }

    /// §7.2: unsorted parents are rejected on the write path.
    #[test]
    fn rejects_unsorted_parents(a in hex64(), b in hex64()) {
        prop_assume!(a != b);
        let (lo, hi) = if a < b { (a, b) } else { (b, a) };
        let rev = make_rev(vec![hi, lo], "x\n");
        let (dir, store) = temp_store();
        let r = store.store_revision(&rev);
        // `to_storage_format` sorts parents, so hand-build the unsorted bytes.
        let sorted = format!("parent:{lo}\nparent:{hi}\n", lo = rev.parents[1], hi = rev.parents[0]);
        let unsorted = format!("parent:{}\nparent:{}\n", rev.parents[0], rev.parents[1]);
        let text = rev.to_storage_format().replace(&sorted, &unsorted);
        prop_assert!(text.contains(&unsorted));
        let text_for_parse = text.clone();
        let raw = store.store_object(&rev.rev_id, text.as_bytes());
        let _ = std::fs::remove_dir_all(dir);
        prop_assert!(r.as_ref().unwrap_err().to_string().contains("out of lexicographic order"), "{:?}", r);
        prop_assert!(raw.is_err());
        prop_assert!(Revision::from_storage_format_strict(&text_for_parse).unwrap_err().to_string().contains("spec 7."));
    }

    /// §7.4 item 5: a revision naming its own rev_id as a parent is rejected.
    /// A computed id can never satisfy this, so the id is supplied (as it
    /// would be over sync); the store must not accept it, whether the claimed
    /// id is checked structurally or by hash.
    #[test]
    fn rejects_self_parent(other in hex64()) {
        let mut rev = make_rev(vec![other], "x\n");
        rev.parents = vec![rev.rev_id.clone()];
        let (dir, store) = temp_store();
        let r = store.store_revision(&rev);
        let text_for_parse = rev.to_storage_format();
        let raw = store.store_object(&rev.rev_id, text_for_parse.as_bytes());
        let _ = std::fs::remove_dir_all(dir);
        prop_assert!(r.as_ref().unwrap_err().to_string().contains("lists itself"), "{:?}", r);
        prop_assert!(raw.is_err());
        // The storage format re-derives rev_id on parse, so a self-parent is only
        // expressible in-memory; `store_revision` is the check that matters.
    }
}

/// §24.1 item 1: a root revision with empty content is valid and round-trips.
#[test]
fn empty_root_round_trips() {
    // An empty document canonicalizes to "\n" (§3.4); hash and store that.
    let canonical = canonicalize("");
    assert_eq!(canonical, "\n");
    let rev = make_rev(vec![], &canonical);
    let (dir, store) = temp_store();
    store
        .store_object(&content_hash(&canonical), canonical.as_bytes())
        .unwrap();
    store.store_revision(&rev).unwrap();
    let read = store.read_revision(&rev.rev_id).unwrap();
    let _ = std::fs::remove_dir_all(dir);
    assert!(read.parents.is_empty());
    assert_eq!(read.content_hash, content_hash(&canonical));
    assert_eq!(read.rev_id, rev.rev_id);
}

/// §7.2: parent ids must be canonical lowercase hex (byte-wise ordering is
/// only meaningful for canonical ids).
#[test]
fn rejects_non_canonical_parent_ids() {
    for bad in ["A".repeat(64), "abc".to_string(), "g".repeat(64)] {
        let rev = make_rev(vec![bad], "x\n");
        let (dir, store) = temp_store();
        let r = store.store_revision(&rev);
        let parsed = Revision::from_storage_format_strict(&rev.to_storage_format());
        let _ = std::fs::remove_dir_all(dir);
        assert!(r.is_err());
        assert!(parsed.is_err());
    }
}

/// Legacy data: a persisted revision with duplicate parents stays readable via
/// the lenient parser (so a whole document isn't lost), but is rejected by the
/// strict parser used for ingest.
#[test]
fn legacy_malformed_revision_is_readable_but_not_ingestible() {
    let p = "a".repeat(64);
    let rev = make_rev(vec![p.clone(), p], "x\n");
    let text = rev.to_storage_format();
    let lenient = Revision::from_storage_format(&text).unwrap();
    assert_eq!(lenient.rev_id, rev.rev_id);
    assert!(Revision::from_storage_format_strict(&text).is_err());
}
