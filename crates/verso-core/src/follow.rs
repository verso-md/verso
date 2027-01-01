//! Re-anchors comments and suggestions when HEAD moves by more than one commit, as in a pull
//! or a merge: to each revision on the way, as in a copy where they were committed one by one
//! (spec Section 14.10).

use std::collections::HashMap;

use serde_json::Value;

use crate::graph::Chains;
use crate::objects::Anchor;
use crate::reanchor::{open_anchor, reanchor_record, AnchorState, NewText};

/// A comment or suggestion on its way to HEAD.
struct Follower {
    /// Its index in the records.
    index: usize,
    /// As it is now.
    record: Value,
    /// Whether it was re-anchored to the HEAD of before.
    is_settled: bool,
}

impl Follower {
    fn anchor(&self) -> Anchor {
        open_anchor(&self.record).expect("only open ones with an anchor are followed")
    }

    fn set_attached(&mut self) {
        // One that was never re-anchored has no state, which means the same.
        if let Some(state) = self.record.get_mut("anchor_state") {
            *state = "attached".into();
        }
    }
}

/// Re-anchor the open `records` to `head`, whose text is `head_text`, through the revisions
/// on the way. `old_head` is the HEAD that they were re-anchored to before, if there was one:
/// `head` itself, or a revision that it descends from. `is_new` says which records weren't,
/// because they came with the revisions. Returns the records to append, as [`reanchor_all_comments`] does.
///
/// `parents` and `text` give the parents and the text of a revision, or `None` if it isn't
/// there. One without a text is left out. If that of `head` aren't known, all are re-anchored
/// to it only.
///
/// `old_head` only saves work: without it, each record starts at the revision that its anchor
/// is for, which can be long ago. It also matters for one whose start isn't known.
///
/// [`reanchor_all_comments`]: crate::reanchor::reanchor_all_comments
pub fn follow(
    records: &[Value],
    old_head: Option<&str>,
    is_new: impl Fn(&Value) -> bool,
    (head, head_text): (&str, &str),
    mut parents: impl FnMut(&str) -> Option<Vec<String>>,
    mut text: impl FnMut(&str) -> Option<String>,
) -> Vec<(Value, AnchorState)> {
    let mut followers: Vec<Follower> = (records.iter().enumerate())
        .filter(|(_, record)| open_anchor(record).is_some_and(|anchor| anchor.rev != head))
        .map(|(index, record)| Follower {
            index,
            record: record.clone(),
            is_settled: false,
        })
        .collect();

    // One that was re-anchored to the old HEAD doesn't change if that is done again. If one
    // does, it wasn't, although it isn't new: a pull that can't move HEAD stores what came
    // with it, and leaves it for later. If such a one doesn't change, it is taken as settled.
    // For one that is stored as attached, that is right except in rare cases with repeated
    // text. So whoever leaves one that isn't has to store it as attached, if
    // [`has_known_start`].
    let is_any_old = followers.iter().any(|follower| !is_new(&follower.record));
    if let Some(old_head) = old_head.filter(|_| is_any_old) {
        let old_text = if old_head == head {
            Some(head_text.to_string())
        } else {
            text(old_head)
        };
        if let Some(old_text) = old_text {
            let old = NewText::new(&old_text);
            for follower in &mut followers {
                follower.is_settled = !is_new(&follower.record)
                    && !step(&mut follower.record.clone(), &old, old_head);
            }
        }
        if old_head == head {
            followers.retain(|follower| !follower.is_settled);
        }
    }
    if followers.is_empty() {
        return Vec::new();
    }

    // Usually, all ways lead through the old HEAD, and what is before it isn't needed.
    let mut known: HashMap<String, Option<Vec<String>>> = HashMap::new();
    let mut parents = |id: &str| {
        let parents = known.entry(id.to_string()).or_insert_with(|| parents(id));
        parents.clone()
    };
    let mut chains = Chains::new(head, old_head, &mut parents);
    if !chains.is_bounded() || followers.iter().any(|follower| !follower.is_settled) {
        chains = Chains::new(head, None, &mut parents);
    }
    let old_at = old_head.and_then(|id| chains.find(id));
    // For each revision, whether its chain goes through the old HEAD.
    let mut is_through_old = vec![false; chains.len()];
    for at in 0..chains.len() {
        is_through_old[at] =
            Some(at) == old_at || chains.next(at).is_some_and(|next| is_through_old[next]);
    }

    // Those that are re-anchored to each revision next, and those that start at it.
    let mut arriving: Vec<Vec<Follower>> = (0..chains.len()).map(|_| Vec::new()).collect();
    let mut starting: Vec<Vec<Follower>> = (0..chains.len()).map(|_| Vec::new()).collect();
    let after_old = old_at.and_then(|at| chains.next(at));
    for follower in followers {
        let start = chains.find(&follower.anchor().rev);
        if follower.is_settled && start.is_none_or(|at| is_through_old[at]) {
            arriving[after_old.unwrap_or(0)].push(follower);
        } else {
            match start {
                Some(at) => starting[at].push(follower),
                None => arriving[0].push(follower),
            }
        }
    }
    // An anchor is only stored where it is attached. If its text isn't there, it was made for
    // another text, such as one with uncommitted changes, and it isn't known where to start.
    let has_settled = |followers: &Vec<Follower>| followers.iter().any(|f| f.is_settled);
    let last_shared = match old_head {
        Some(old_head) if starting.iter().any(has_settled) => {
            chains.last_shared(&Chains::new(old_head, None, &mut parents))
        }
        _ => (0..chains.len()).collect(),
    };
    let mut ahead: Vec<Vec<(usize, Follower)>> = (0..chains.len()).map(|_| Vec::new()).collect();
    for (at, starting) in starting.into_iter().enumerate() {
        if starting.is_empty() {
            continue;
        }
        let start_text = text(chains.id(at));
        let start = start_text.as_deref().map(NewText::new);
        for mut follower in starting {
            let is_held = (start.as_ref()).is_some_and(|start| start.holds(&follower.anchor()));
            if !is_held {
                let after_old = after_old.filter(|_| follower.is_settled);
                arriving[after_old.unwrap_or(0)].push(follower);
                continue;
            }
            follower.set_attached();
            if follower.is_settled && last_shared[at] != at {
                ahead[last_shared[at]].push((at, follower));
            } else {
                arriving[chains.next(at).expect("not HEAD")].push(follower);
            }
        }
    }
    // The chain to the old HEAD begins with the same revisions, where the anchor was already
    // the one that is stored: one that changes has another `rev`. So its state at the last of
    // them doesn't depend on those before. If the anchor would change there after all, it was
    // kept because the annotation was stale and its text is there several times, and only the
    // revisions before tell since when.
    for (at, ahead) in ahead.into_iter().enumerate() {
        if ahead.is_empty() {
            continue;
        }
        let shared_text = text(chains.id(at));
        let shared = shared_text.as_deref().map(NewText::new);
        for (start, follower) in ahead {
            let mut there = follower.record.clone();
            if let Some(shared) = &shared {
                step(&mut there, shared, chains.id(at));
            }
            let (from, record) = if shared.is_some() && there["anchor"] == follower.record["anchor"]
            {
                (at, there)
            } else {
                (start, follower.record)
            };
            let next = chains.next(from).expect("not HEAD");
            arriving[next].push(Follower { record, ..follower });
        }
    }

    // Each is before those it descends from, so this goes from the oldest to HEAD. All that
    // pass a revision share its text, which is only read and prepared once.
    for at in (1..chains.len()).rev() {
        let mut here = std::mem::take(&mut arriving[at]);
        if here.is_empty() {
            continue;
        }
        if let Some(text) = text(chains.id(at)) {
            let new = NewText::new(&text);
            for follower in &mut here {
                step(&mut follower.record, &new, chains.id(at));
            }
        }
        arriving[chains.next(at).expect("not HEAD")].append(&mut here);
    }
    let mut last = std::mem::take(&mut arriving[0]);
    last.sort_by_key(|follower| follower.index);
    let new = NewText::new(head_text);
    (last.into_iter())
        .filter_map(|mut follower| {
            step(&mut follower.record, &new, head);
            let state = match follower.record["anchor_state"].as_str() {
                Some("stale") => AnchorState::Stale,
                Some("orphaned") => AnchorState::Orphaned,
                _ => AnchorState::Attached,
            };
            (follower.record != records[follower.index]).then_some((follower.record, state))
        })
        .collect()
}

/// Whether it is known where to start with the open comment or suggestion `record`: `text`, that
/// of the revision its anchor is for, has the anchored text there. It is attached there then,
/// whatever state is stored.
pub fn has_known_start(record: &Value, text: &str) -> bool {
    open_anchor(record).is_some_and(|anchor| NewText::new(text).holds(&anchor))
}

/// Re-anchor `record` to `new`, the text of `rev`. Whether that changed anything.
fn step(record: &mut Value, new: &NewText, rev: &str) -> bool {
    let anchor = open_anchor(record).filter(|anchor| anchor.rev != rev);
    let updated = anchor.and_then(|anchor| reanchor_record(record, &anchor, new, rev));
    let is_changed = updated.is_some();
    if let Some((updated, _)) = updated {
        *record = updated;
    }
    is_changed
}
