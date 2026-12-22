//! Property tests for merge-base selection (spec §9.1 definition, §9.2
//! algorithm, §9.3 selection) against `find_merge_base`.
//!
//! The oracle below is written from the §9.1 text only: full ancestor sets,
//! intersect, drop every element that is a proper ancestor of another
//! element. It shares no code with `verso_core::graph`.

mod common;

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use common::arb_dag;
use proptest::prelude::*;
use verso_core::canon::content_hash;
use verso_core::graph::{find_merge_base, merge_base_with};
use verso_core::objects::Revision;
use verso_core::store::Store;

// ---------------------------------------------------------------------------
// Oracle (§9.1)
// ---------------------------------------------------------------------------

type Parents = HashMap<String, Vec<String>>;

fn parent_map(dag: &[Revision]) -> Parents {
    dag.iter()
        .map(|r| (r.rev_id.clone(), r.parents.clone()))
        .collect()
}

/// §9.1 "Ancestor": reachable via parent edges; every revision is an
/// ancestor of itself.
fn anc(g: &Parents, x: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut todo = vec![x.to_string()];
    while let Some(n) = todo.pop() {
        if seen.insert(n.clone()) {
            todo.extend(g[&n].iter().cloned());
        }
    }
    seen
}

/// §9.1 LCA set: common ancestors minus every proper ancestor of another
/// common ancestor.
fn oracle_lcas(g: &Parents, a: &str, b: &str) -> BTreeSet<String> {
    let common: BTreeSet<String> = anc(g, a).intersection(&anc(g, b)).cloned().collect();
    common
        .iter()
        .filter(|x| {
            !common
                .iter()
                .any(|y| y != *x && anc(g, y).contains(x.as_str()))
        })
        .cloned()
        .collect()
}

/// §9.3: lexicographically smallest LCA (bytewise on the hex id), or None.
fn oracle_base(g: &Parents, a: &str, b: &str) -> Option<String> {
    oracle_lcas(g, a, b).into_iter().min()
}

// ---------------------------------------------------------------------------
// Store helpers
// ---------------------------------------------------------------------------

struct Tmp {
    store: Store,
    dir: PathBuf,
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn store_of<'a>(revs: impl IntoIterator<Item = &'a Revision>) -> Tmp {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "verso_prop_mb_{}_{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::init(&dir, "document").unwrap();
    for r in revs {
        store.store_revision(r).unwrap();
    }
    Tmp { store, dir }
}

fn mk(parents: &[&Revision], tag: &str) -> Revision {
    let mut ps: Vec<String> = parents.iter().map(|r| r.rev_id.clone()).collect();
    ps.sort();
    let hash = content_hash(&format!("{tag}\n"));
    let rev_id = Revision::compute_id(&ps, "c0ffee0000000000", Some(tag), &hash, &[]);
    Revision {
        rev_id,
        parents: ps,
        contributor: "c0ffee0000000000".into(),
        message: Some(tag.into()),
        content_hash: hash,
        assets: vec![],
        created_at: "2024-01-01T00:00:00Z".into(),
        session: None,
    }
}

/// Check `find_merge_base` against the oracle for one pair.
fn check_pair(t: &Tmp, g: &Parents, a: &str, b: &str) -> Result<(), TestCaseError> {
    match oracle_base(g, a, b) {
        Some(expect) => {
            // §9.3 rows 1-2.
            prop_assert_eq!(
                find_merge_base(&t.store, a, b).unwrap(),
                Some(expect.clone())
            );
            prop_assert_eq!(
                merge_base_with(a, b, |id| Ok::<_, ()>(g[id].clone())),
                Ok(Some(expect))
            );
        }
        None => {
            // §9.3 row 3: empty document base.
            prop_assert_eq!(
                merge_base_with(a, b, |id| Ok::<_, ()>(g[id].clone())),
                Ok(None)
            );
            prop_assert_eq!(find_merge_base(&t.store, a, b).unwrap(), None);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// §9.1-§9.3: algorithm agrees with the brute-force definition for every
    /// pair; §9.3 disjoint ⇒ zero-line base.
    #[test]
    fn matches_definition(dag in arb_dag()) {
        let g = parent_map(&dag);
        let t = store_of(&dag);
        for a in &dag {
            for b in &dag {
                check_pair(&t, &g, &a.rev_id, &b.rev_id)?;
            }
        }
    }

    /// §9.1 (every revision is its own ancestor): base(x, x) = x.
    #[test]
    fn reflexive(dag in arb_dag()) {
        let t = store_of(&dag);
        for x in &dag {
            prop_assert_eq!(find_merge_base(&t.store, &x.rev_id, &x.rev_id).unwrap(), Some(x.rev_id.clone()));
        }
    }

    /// Symmetry (not stated in §9; required for §8.4 commutativity across
    /// clients merging in opposite order).
    #[test]
    fn symmetric(dag in arb_dag()) {
        let t = store_of(&dag);
        for a in &dag {
            for b in &dag {
                prop_assert_eq!(
                    find_merge_base(&t.store, &a.rev_id, &b.rev_id).unwrap(),
                    find_merge_base(&t.store, &b.rev_id, &a.rev_id).unwrap()
                );
            }
        }
    }

    /// §9.1: if a is an ancestor of b, base(a, b) = a.
    #[test]
    fn ancestor_case(dag in arb_dag()) {
        let g = parent_map(&dag);
        let t = store_of(&dag);
        for b in &dag {
            for a in anc(&g, &b.rev_id) {
                prop_assert_eq!(find_merge_base(&t.store, &a, &b.rev_id).unwrap(), Some(a.clone()));
                prop_assert_eq!(find_merge_base(&t.store, &b.rev_id, &a).unwrap(), Some(a));
            }
        }
    }

    /// §9.3 / §24.3 item 10: no common ancestor ⇒ empty (zero-line) base.
    #[test]
    fn disjoint_is_empty(dag in arb_dag()) {
        let g = parent_map(&dag);
        let t = store_of(&dag);
        for a in &dag {
            for b in &dag {
                if oracle_lcas(&g, &a.rev_id, &b.rev_id).is_empty() {
                    prop_assert_eq!(find_merge_base(&t.store, &a.rev_id, &b.rev_id).unwrap(), None);
                }
            }
        }
    }

    /// Same logical DAG, different store insertion order ⇒ same base.
    #[test]
    fn store_layout_independent(
        (dag, shuffled) in arb_dag().prop_flat_map(|d| {
            let s = Just(d.clone()).prop_shuffle();
            (Just(d), s)
        })
    ) {
        let t1 = store_of(&dag);
        let t2 = store_of(&shuffled);
        for a in &dag {
            for b in &dag {
                prop_assert_eq!(
                    find_merge_base(&t1.store, &a.rev_id, &b.rev_id).unwrap(),
                    find_merge_base(&t2.store, &a.rev_id, &b.rev_id).unwrap()
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Pinned shapes (random DAGs rarely hit these; §9.2, §9.3)
// ---------------------------------------------------------------------------

fn check_all_pairs(revs: &[&Revision]) {
    let owned: Vec<Revision> = revs.iter().map(|r| (*r).clone()).collect();
    let g = parent_map(&owned);
    let t = store_of(&owned);
    for a in &owned {
        for b in &owned {
            check_pair(&t, &g, &a.rev_id, &b.rev_id).unwrap();
        }
    }
}

#[test]
fn shape_linear_and_single_node() {
    let a = mk(&[], "a");
    let b = mk(&[&a], "b");
    let c = mk(&[&b], "c");
    check_all_pairs(&[&a, &b, &c]);
    check_all_pairs(&[&a]);
}

#[test]
fn shape_fork_join() {
    let r = mk(&[], "r");
    let x = mk(&[&r], "x");
    let y = mk(&[&r], "y");
    let m = mk(&[&x, &y], "m");
    check_all_pairs(&[&r, &x, &y, &m]);
}

#[test]
fn shape_criss_cross_two_lcas() {
    let r = mk(&[], "r");
    let x = mk(&[&r], "x");
    let y = mk(&[&r], "y");
    let a = mk(&[&x, &y], "a");
    let b = mk(&[&x, &y], "b2");
    let g = parent_map(&[r.clone(), x.clone(), y.clone(), a.clone(), b.clone()]);
    let lcas = oracle_lcas(&g, &a.rev_id, &b.rev_id);
    assert_eq!(lcas.len(), 2);
    check_all_pairs(&[&r, &x, &y, &a, &b]);
}

/// The shallowest common ancestor reached from B is a proper ancestor of
/// another common ancestor: the shape a first-hit BFS gets wrong.
#[test]
fn shape_nested_candidates() {
    let r = mk(&[], "r");
    let deep = mk(&[&r], "deep"); // common ancestor, proper ancestor of `mid`
    let mid = mk(&[&deep], "mid");
    let a = mk(&[&mid], "a");
    let b = mk(&[&r, &mid], "b"); // B reaches r directly (depth 1) and mid
    let g = parent_map(&[r.clone(), deep.clone(), mid.clone(), a.clone(), b.clone()]);
    assert_eq!(
        oracle_lcas(&g, &a.rev_id, &b.rev_id),
        BTreeSet::from([mid.rev_id.clone()])
    );
    check_all_pairs(&[&r, &deep, &mid, &a, &b]);
}

#[test]
fn shape_disjoint_components() {
    let a1 = mk(&[], "a1");
    let a2 = mk(&[&a1], "a2");
    let b1 = mk(&[], "b1");
    let b2 = mk(&[&b1], "b2");
    check_all_pairs(&[&a1, &a2, &b1, &b2]);
}
