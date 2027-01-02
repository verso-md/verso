use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};

use crate::store::Store;

/// The merge base of `rev_a` and `rev_b` read from `store` (spec §9.3), or
/// `None` when their histories are disjoint. `None` means the base is the empty
/// document (zero lines, no assets); no revision object is created for it, so
/// this never writes to the store.
pub fn find_merge_base(store: &Store, rev_a: &str, rev_b: &str) -> Result<Option<String>> {
    merge_base_with(rev_a, rev_b, store_parents(store))
}

/// A parent lookup for [`merge_base_with`] and [`is_ancestor_with`] that
/// reads revisions from `store`, failing on a missing or unreadable one.
pub fn store_parents(store: &Store) -> impl FnMut(&str) -> Result<Vec<String>> + '_ {
    |id| {
        store
            .read_revision(id)
            .map(|rev| rev.parents)
            .with_context(|| format!("failed to read revision {} while walking history", id))
    }
}

/// The merge base of `rev_a` and `rev_b` (spec Section 9): the
/// lexicographically smallest of their lowest common ancestors, or `None`
/// when they share no ancestor. `parents` returns a revision's parent IDs;
/// an error from it (e.g. a missing or unreadable revision) aborts the
/// search and is returned as-is, rather than truncating the walk, since a
/// truncated walk can yield a wrong base.
///
/// Every common ancestor is an ancestor of some "hit": a revision where the
/// walk from `rev_b` first enters `rev_a`'s ancestor set. So the LCAs are the
/// hits that are not a proper ancestor of another hit. Reads every ancestor
/// of `rev_a` and every ancestor of `rev_b` that isn't one, each once.
///
/// Storage-agnostic so backends that don't use [`Store`] (e.g. a server's
/// in-memory documents) pick the same base [`find_merge_base`] does.
pub fn merge_base_with<F, E>(rev_a: &str, rev_b: &str, mut parents: F) -> Result<Option<String>, E>
where
    F: FnMut(&str) -> Result<Vec<String>, E>,
{
    // All ancestors of rev_a (itself included), with their parents.
    let mut ancestors_a: HashMap<String, Vec<String>> = HashMap::new();
    let mut stack = vec![rev_a.to_string()];
    while let Some(id) = stack.pop() {
        if ancestors_a.contains_key(&id) {
            continue;
        }
        let ps = parents(&id)?;
        stack.extend(ps.iter().cloned());
        ancestors_a.insert(id, ps);
    }

    // Walk rev_b's ancestors, stopping at revisions in rev_a's set.
    let mut hits: HashSet<String> = HashSet::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut stack = vec![rev_b.to_string()];
    while let Some(id) = stack.pop() {
        if !visited.insert(id.clone()) {
            continue;
        }
        if ancestors_a.contains_key(&id) {
            hits.insert(id);
        } else {
            stack.extend(parents(&id)?);
        }
    }

    // Drop hits that are proper ancestors of other hits. Every hit is in
    // rev_a's set, so are all their ancestors, and their parents are known.
    let mut proper: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = hits
        .iter()
        .flat_map(|h| ancestors_a[h].iter().map(String::as_str))
        .collect();
    while let Some(id) = stack.pop() {
        if proper.insert(id) {
            stack.extend(ancestors_a[id].iter().map(String::as_str));
        }
    }

    Ok(hits
        .into_iter()
        .filter(|h| !proper.contains(h.as_str()))
        .min())
}

/// Whether `ancestor` is `rev` or one of its ancestors, with `parents` as in
/// [`merge_base_with`]: an error from it aborts the walk. Only revisions the
/// walk reaches are looked up, so a missing revision on a branch not searched
/// before `ancestor` is found doesn't surface.
pub fn is_ancestor_with<F, E>(ancestor: &str, rev: &str, mut parents: F) -> Result<bool, E>
where
    F: FnMut(&str) -> Result<Vec<String>, E>,
{
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![rev.to_string()];
    while let Some(id) = stack.pop() {
        if id == ancestor {
            return Ok(true);
        }
        if seen.insert(id.clone()) {
            stack.extend(parents(&id)?);
        }
    }
    Ok(false)
}

/// `rev` and all of its ancestors, with `parents` as in [`merge_base_with`]: an error from
/// it aborts the walk.
pub(crate) fn ancestors_with<F, E>(
    rev: &str,
    mut parents: F,
) -> Result<std::collections::HashSet<String>, E>
where
    F: FnMut(&str) -> Result<Vec<String>, E>,
{
    let mut found = std::collections::HashSet::new();
    let mut stack = vec![rev.to_string()];
    while let Some(id) = stack.pop() {
        if !found.contains(&id) {
            stack.extend(parents(&id)?);
            found.insert(id);
        }
    }
    Ok(found)
}

/// The chains of revisions, each a parent of the next, that lead to a revision: for each that
/// it descends from, the longest one (Section 14.10).
pub(crate) struct Chains {
    /// The revision and those it descends from, each after all of its children.
    ids: Vec<String>,
    index: HashMap<String, usize>,
    /// The index of the next revision on the chain of each. The first has none, and its own.
    next: Vec<usize>,
    /// Whether all ways back from the revision end at `stop`.
    is_bounded: bool,
}

impl Chains {
    /// The chains to `head`. Those of the revisions that `stop` descends from, if there is
    /// one, are left out, unless another way back from `head` leads to them. `parents` is
    /// `None` for a revision that isn't there, which is then on no chain. `head` always is on
    /// one, at least alone.
    pub(crate) fn new(
        head: &str,
        stop: Option<&str>,
        mut parents: impl FnMut(&str) -> Option<Vec<String>>,
    ) -> Chains {
        let mut known: HashMap<String, Vec<String>> = HashMap::new();
        let mut children: HashMap<String, usize> = HashMap::new();
        let mut missing = HashSet::new();
        let mut is_bounded = stop.is_some();
        let mut stack = vec![head.to_string()];
        while let Some(id) = stack.pop() {
            if known.contains_key(&id) || missing.contains(&id) {
                continue;
            }
            let is_stop = Some(id.as_str()) == stop;
            let found = if is_stop {
                Some(Vec::new())
            } else {
                parents(&id)
            };
            is_bounded &= is_stop || found.as_ref().is_some_and(|ids| !ids.is_empty());
            let is_head = known.is_empty();
            let Some(mut found) = found.or_else(|| is_head.then(Vec::new)) else {
                missing.insert(id);
                continue;
            };
            found.sort();
            found.dedup();
            for parent in &found {
                *children.entry(parent.clone()).or_default() += 1;
            }
            stack.extend(found.iter().cloned());
            known.insert(id, found);
        }

        let mut chains = Chains {
            ids: Vec::with_capacity(known.len()),
            index: HashMap::with_capacity(known.len()),
            next: Vec::with_capacity(known.len()),
            is_bounded,
        };
        // For each, how long its chain is, and the next revision on it.
        let mut best: HashMap<String, (usize, usize)> = HashMap::new();
        let mut ready = vec![head.to_string()];
        while let Some(id) = ready.pop() {
            let Some(parents) = known.remove(&id) else {
                continue;
            };
            let at = chains.ids.len();
            let (len, next) = best.get(&id).copied().unwrap_or((0, at));
            for parent in parents {
                let better = best.get(&parent).is_none_or(|&(other_len, other)| {
                    len + 1 > other_len || (len + 1 == other_len && id < chains.ids[other])
                });
                if better {
                    best.insert(parent.clone(), (len + 1, at));
                }
                let left = children.get_mut(&parent).expect("counted above");
                *left -= 1;
                if *left == 0 {
                    ready.push(parent);
                }
            }
            chains.index.insert(id.clone(), at);
            chains.ids.push(id);
            chains.next.push(next);
        }
        chains
    }

    pub(crate) fn len(&self) -> usize {
        self.ids.len()
    }

    /// Where `id` is, if it is the revision that the chains lead to, or one that it descends
    /// from. That revision is at 0, and each is before those it descends from.
    pub(crate) fn find(&self, id: &str) -> Option<usize> {
        self.index.get(id).copied()
    }

    pub(crate) fn id(&self, at: usize) -> &str {
        &self.ids[at]
    }

    /// The next revision on the chain from the one at `at`, if that isn't the last.
    pub(crate) fn next(&self, at: usize) -> Option<usize> {
        (at > 0).then(|| self.next[at])
    }

    /// For each revision, the last one up to which its chain is the same as in `other`, or
    /// itself if it isn't in that.
    pub(crate) fn last_shared(&self, other: &Chains) -> Vec<usize> {
        let mut shared: Vec<usize> = (0..self.len()).collect();
        for at in 1..self.len() {
            let next = self.next[at];
            let other_next = (other.find(&self.ids[at])).and_then(|at| other.next(at));
            if other_next.is_some_and(|there| other.ids[there] == self.ids[next]) {
                shared[at] = shared[next];
            }
        }
        shared
    }

    pub(crate) fn is_bounded(&self) -> bool {
        self.is_bounded
    }
}

/// Select the `n` revisions nearest `head` in the revision graph, by
/// breadth-first distance following parent edges (Section 23.5's
/// `recent:<N>` semantics). Ties at the cutoff distance break by
/// lexicographically smaller `rev_id`.
///
/// Processes the graph one BFS layer (distance) at a time and stops as soon
/// as enough revisions have been collected, rather than walking the entire
/// ancestor history — `--keep-recent <small N>` on a long-lived document
/// should cost O(N), not O(total revision count).
pub fn select_recent(store: &Store, head: &str, n: usize) -> Result<Vec<String>> {
    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(head.to_string());
    let mut frontier: Vec<String> = vec![head.to_string()];
    let mut selected: Vec<String> = Vec::new();

    while !frontier.is_empty() && selected.len() < n {
        let mut layer = frontier.clone();
        layer.sort();
        let remaining = n - selected.len();
        layer.truncate(remaining);
        selected.extend(layer);

        if selected.len() >= n {
            break;
        }

        let mut next_frontier = Vec::new();
        for id in &frontier {
            let rev = store.read_revision(id).with_context(|| {
                format!("failed to read revision {} while computing recent set", id)
            })?;
            for parent in &rev.parents {
                if visited.insert(parent.clone()) {
                    next_frontier.push(parent.clone());
                }
            }
        }
        frontier = next_frontier;
    }

    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::{compute_contributor_id, Revision};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn tmp_dir() -> std::path::PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("verso_graph_test_{}_{}", std::process::id(), n));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Store a revision with the given parents and return its rev_id.
    fn commit(store: &Store, parents: &[String], message: &str) -> String {
        let contributor = compute_contributor_id("test@example.com");
        let content = format!("content-{}", message);
        let content_hash = crate::canon::content_hash(&content);
        store
            .store_object(&content_hash, content.as_bytes())
            .unwrap();
        let id = Revision::compute_id(parents, &contributor, Some(message), &content_hash, &[]);
        let rev = Revision {
            rev_id: id.clone(),
            parents: parents.to_vec(),
            contributor,
            message: Some(message.to_string()),
            content_hash,
            assets: vec![],
            created_at: "2026-01-01T00:00:00.000Z".to_string(),
            session: None,
        };
        store.store_revision(&rev).unwrap();
        id
    }

    #[test]
    fn select_recent_orders_by_bfs_distance_from_head() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();

        let r0 = commit(&store, &[], "root");
        let r1 = commit(&store, std::slice::from_ref(&r0), "one");
        let r2 = commit(&store, std::slice::from_ref(&r1), "two");
        let r3 = commit(&store, std::slice::from_ref(&r2), "three");

        assert_eq!(select_recent(&store, &r3, 1).unwrap(), vec![r3.clone()]);
        assert_eq!(
            select_recent(&store, &r3, 2).unwrap(),
            vec![r3.clone(), r2.clone()]
        );
        assert_eq!(
            select_recent(&store, &r3, 10).unwrap(),
            vec![r3, r2, r1, r0]
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn select_recent_breaks_ties_by_lexicographic_rev_id() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();

        // Diamond: base -> {left, right} -> merge. left and right sit at the
        // same BFS distance from merge, so N=2 must pick merge plus whichever
        // of {left, right} has the lexicographically smaller rev_id.
        let base = commit(&store, &[], "base");
        let left = commit(&store, std::slice::from_ref(&base), "left");
        let right = commit(&store, std::slice::from_ref(&base), "right");
        let mut parents = vec![left.clone(), right.clone()];
        parents.sort();
        let merge = commit(&store, &parents, "merge");

        let selected = select_recent(&store, &merge, 2).unwrap();
        let expected_second = std::cmp::min(left.clone(), right.clone());
        assert_eq!(selected, vec![merge.clone(), expected_second]);

        let selected_all = select_recent(&store, &merge, 10).unwrap();
        assert_eq!(selected_all.len(), 4);
        assert_eq!(selected_all[0], merge);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn select_recent_caps_at_available_revision_count() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();
        let r0 = commit(&store, &[], "only");

        assert_eq!(select_recent(&store, &r0, 100).unwrap(), vec![r0]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn select_recent_stops_without_exploring_past_the_cutoff_layer() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();

        // r0's parent is never stored. A BFS that fully walks history before
        // truncating would try to read it and fail; select_recent must stop
        // as soon as it has collected `n` revisions instead.
        let bogus_parent = "f".repeat(64);
        let r0 = commit(&store, &[bogus_parent], "one");
        let r1 = commit(&store, std::slice::from_ref(&r0), "two");

        let selected = select_recent(&store, &r1, 2).unwrap();
        assert_eq!(selected, vec![r1, r0]);

        fs::remove_dir_all(&dir).unwrap();
    }

    fn merge_base_in(graph: &[(&str, &[&str])], a: &str, b: &str) -> Option<String> {
        let parents: std::collections::HashMap<&str, Vec<String>> = graph
            .iter()
            .map(|(id, ps)| (*id, ps.iter().map(|p| p.to_string()).collect()))
            .collect();
        merge_base_with(a, b, |id| {
            parents.get(id).cloned().ok_or_else(|| id.to_string())
        })
        .unwrap()
    }

    #[test]
    fn ancestor_is_its_own_merge_base() {
        let g: &[(&str, &[&str])] = &[("r", &[]), ("a", &["r"]), ("b", &["a"]), ("c", &["b"])];
        assert_eq!(merge_base_in(g, "c", "a").as_deref(), Some("a"));
        assert_eq!(merge_base_in(g, "a", "c").as_deref(), Some("a"));
        assert_eq!(merge_base_in(g, "c", "c").as_deref(), Some("c"));
    }

    #[test]
    fn diverged_branches_meet_at_fork() {
        let g: &[(&str, &[&str])] = &[
            ("r", &[]),
            ("f", &["r"]),
            ("x1", &["f"]),
            ("x2", &["x1"]),
            ("y1", &["f"]),
            ("m", &["x2", "y1"]),
            ("z", &["y1"]),
        ];
        assert_eq!(merge_base_in(g, "x2", "y1").as_deref(), Some("f"));
        // After a merge, the merged-in branch tip is the base.
        assert_eq!(merge_base_in(g, "m", "z").as_deref(), Some("y1"));
    }

    #[test]
    fn criss_cross_picks_lexicographically_smallest_lca() {
        // r -> {p, q}; p -> p1. a1 = merge(p, q) and b1 = merge(p1, q) made
        // independently. Both p and q are LCAs of a1 and b1. A walk from b1
        // reaches q before p, so a first-hit search would pick q.
        let g: &[(&str, &[&str])] = &[
            ("r", &[]),
            ("p", &["r"]),
            ("q", &["r"]),
            ("p1", &["p"]),
            ("a1", &["p", "q"]),
            ("b1", &["p1", "q"]),
        ];
        assert_eq!(merge_base_in(g, "a1", "b1").as_deref(), Some("p"));
        assert_eq!(merge_base_in(g, "b1", "a1").as_deref(), Some("p"));

        // Same shape with the larger-named LCA first in parent order, three LCAs.
        let g: &[(&str, &[&str])] = &[
            ("r", &[]),
            ("z", &["r"]),
            ("m", &["r"]),
            ("c", &["r"]),
            ("a", &["z", "m", "c"]),
            ("b", &["z", "m", "c"]),
        ];
        assert_eq!(merge_base_in(g, "a", "b").as_deref(), Some("c"));
        assert_eq!(merge_base_in(g, "b", "a").as_deref(), Some("c"));
    }

    #[test]
    fn non_minimal_first_hit_is_discarded() {
        // b reaches "a0" (a proper ancestor of "x") one step before it reaches
        // "x", so a first-hit walk from b would return "a0". The only LCA is x.
        //
        //   a0 - x - ... - A
        //    \    \
        //     b ---- y - b2
        let g: &[(&str, &[&str])] = &[
            ("a0", &[]),
            ("x", &["a0"]),
            ("x2", &["x"]),
            ("x3", &["x2"]),
            ("A", &["x3"]),
            ("y1", &["x"]),
            ("y2", &["y1"]),
            ("y3", &["y2"]),
            ("B", &["a0", "y3"]),
        ];
        assert_eq!(merge_base_in(g, "A", "B").as_deref(), Some("x"));
        assert_eq!(merge_base_in(g, "B", "A").as_deref(), Some("x"));
    }

    #[test]
    fn matches_section_9_definition_on_random_dags() {
        use std::collections::{HashMap, HashSet};
        // Small LCG so the test is deterministic without a rand dependency.
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        for _ in 0..300 {
            // Node i may only have parents < i; names are shuffled so rev_id
            // order is unrelated to topological order.
            let n = 2 + next(12) as usize;
            let names: Vec<String> = (0..n).map(|i| format!("{:02}", (i * 7 + 3) % 97)).collect();
            let mut parents: HashMap<String, Vec<String>> = HashMap::new();
            for i in 0..n {
                let mut ps: Vec<String> = (0..i)
                    .filter(|_| next(3) == 0)
                    .map(|j| names[j].clone())
                    .collect();
                ps.sort();
                parents.insert(names[i].clone(), ps);
            }
            let ancestors = |x: &str| {
                let mut seen = HashSet::new();
                let mut stack = vec![x.to_string()];
                while let Some(id) = stack.pop() {
                    if seen.insert(id.clone()) {
                        stack.extend(parents[&id].iter().cloned());
                    }
                }
                seen
            };
            let a = &names[next(n as u64) as usize];
            let b = &names[next(n as u64) as usize];
            let common: HashSet<String> =
                ancestors(a).intersection(&ancestors(b)).cloned().collect();
            let expected = common
                .iter()
                .filter(|x| !common.iter().any(|y| y != *x && ancestors(y).contains(*x)))
                .min()
                .cloned();
            let got = merge_base_with(a, b, |id| Ok::<_, ()>(parents[id].clone())).unwrap();
            assert_eq!(got, expected, "a={a} b={b} parents={parents:?}");
        }
    }

    #[test]
    fn unrelated_has_no_base() {
        let g: &[(&str, &[&str])] = &[("r1", &[]), ("a", &["r1"]), ("r2", &[]), ("b", &["r2"])];
        assert_eq!(merge_base_in(g, "a", "b"), None);
    }

    #[test]
    fn unknown_revision_is_an_error() {
        let g: std::collections::HashMap<&str, Vec<String>> = [
            ("a", vec!["gone".to_string()]),
            ("b", vec!["a".to_string()]),
            ("c", vec!["a".to_string()]),
        ]
        .into_iter()
        .collect();
        let lookup = |id: &str| g.get(id).cloned().ok_or_else(|| id.to_string());
        assert_eq!(merge_base_with("b", "c", lookup), Err("gone".to_string()));
        assert_eq!(
            merge_base_with("b", "nope", lookup),
            Err("gone".to_string())
        );
        assert_eq!(
            merge_base_with("nope", "b", lookup),
            Err("nope".to_string())
        );
        // Missing only on rev_b's side, past rev_a's history.
        let g: std::collections::HashMap<&str, Vec<String>> = [
            ("r", vec![]),
            ("a", vec!["r".to_string()]),
            ("b", vec!["r".to_string(), "gone".to_string()]),
        ]
        .into_iter()
        .collect();
        let lookup = |id: &str| g.get(id).cloned().ok_or_else(|| id.to_string());
        assert_eq!(merge_base_with("a", "b", lookup), Err("gone".to_string()));
        assert_eq!(is_ancestor_with("x", "b", lookup), Err("gone".to_string()));
    }

    fn dir_stats(d: &std::path::Path) -> (usize, u64) {
        let mut n = 0;
        let mut bytes = 0;
        for e in fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                let (a, b) = dir_stats(&p);
                n += a;
                bytes += b;
            } else {
                n += 1;
                bytes += fs::metadata(&p).unwrap().len();
            }
        }
        (n, bytes)
    }

    #[test]
    fn find_merge_base_on_store() {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").unwrap();

        let r = commit(&store, &[], "root");
        let p = commit(&store, std::slice::from_ref(&r), "p");
        let q = commit(&store, std::slice::from_ref(&r), "q");
        let p1 = commit(&store, std::slice::from_ref(&p), "p1");
        let q1 = commit(&store, std::slice::from_ref(&q), "q1");
        let sorted = |mut v: Vec<String>| {
            v.sort();
            v
        };
        let a = commit(&store, &sorted(vec![p.clone(), q.clone()]), "a");
        // From b_p the walk reaches q first; from b_q it reaches p first. A
        // first-hit search gets one of these wrong whatever the hash order.
        let b_p = commit(&store, &sorted(vec![p1.clone(), q.clone()]), "b_p");
        let b_q = commit(&store, &sorted(vec![p.clone(), q1.clone()]), "b_q");

        // Single LCA, and x with itself.
        assert_eq!(find_merge_base(&store, &p, &q).unwrap(), Some(r));
        assert_eq!(find_merge_base(&store, &a, &a).unwrap(), Some(a.clone()));
        // Criss-cross: the smaller of the two LCAs, in either argument order.
        let smallest = std::cmp::min(p.clone(), q.clone());
        for b in [&b_p, &b_q] {
            assert_eq!(
                find_merge_base(&store, &a, b).unwrap(),
                Some(smallest.clone())
            );
            assert_eq!(
                find_merge_base(&store, b, &a).unwrap(),
                Some(smallest.clone())
            );
        }

        // Disjoint histories have no base revision (empty document), and
        // looking one up writes nothing to the store.
        let other = commit(&store, &[], "other-root");
        let before = dir_stats(&dir);
        assert_eq!(find_merge_base(&store, &a, &other).unwrap(), None);
        assert_eq!(dir_stats(&dir), before);

        // A missing ancestor is an error, not a truncated walk.
        let orphan = commit(&store, &["f".repeat(64)], "orphan");
        let err = find_merge_base(&store, &orphan, &a).unwrap_err();
        assert!(
            format!("{err:#}").contains("while walking history"),
            "{err:#}"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn is_ancestor_follows_parents() {
        let g: &[(&str, &[&str])] = &[("r", &[]), ("a", &["r"]), ("b", &["r"]), ("m", &["a", "b"])];
        let parents: std::collections::HashMap<&str, Vec<String>> = g
            .iter()
            .map(|(id, ps)| (*id, ps.iter().map(|p| p.to_string()).collect()))
            .collect();
        let anc = |a: &str, r: &str| {
            is_ancestor_with(a, r, |id| {
                parents.get(id).cloned().ok_or_else(|| id.to_string())
            })
            .unwrap()
        };
        assert!(anc("b", "m"));
        assert!(anc("m", "m"));
        assert!(anc("r", "m"));
        assert!(!anc("b", "a"));
        assert!(!anc("m", "a"));
    }
}
