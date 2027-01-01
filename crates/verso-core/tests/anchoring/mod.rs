//! What the tests of anchors in tables and in prose share.

use std::ops::Range;

use serde_json::{json, Value};
use verso_core::anchor::build_anchor;
use verso_core::follow::follow;
use verso_core::objects::Anchor;
use verso_core::reanchor::reanchor_all_comments;

/// Re-anchor `record` to `text`, as a commit does. `None` if no record is written.
fn update(record: &Value, text: &str, rev: &str) -> Option<Value> {
    let updates = reanchor_all_comments(std::slice::from_ref(record), text, rev);
    let (updated, _) = updates.into_iter().next()?;
    assert!(updated["anchor_state"].is_string());
    Some(updated)
}

/// Re-anchor `record` to `text`, as a commit does. A record that needs no change
/// is attached where it was.
pub fn commit(record: &Value, text: &str, rev: &str) -> Value {
    update(record, text, rev).unwrap_or_else(|| record.clone())
}

/// Re-anchor `record`, which is for `rev0` with the first of `texts`, as a pull does that
/// brings all of the others.
fn pull(record: &Value, texts: &[String]) -> Value {
    let index = |id: &str| id.strip_prefix("rev")?.parse::<usize>().ok();
    let last = texts.len() - 1;
    let updates = follow(
        std::slice::from_ref(record),
        Some("rev0"),
        |_| false,
        (&format!("rev{last}"), &texts[last]),
        |id| {
            Some(
                index(id)?
                    .checked_sub(1)
                    .map(|i| format!("rev{i}"))
                    .into_iter()
                    .collect(),
            )
        },
        |id| texts.get(index(id)?).cloned(),
    );
    let updated = updates.into_iter().next();
    updated.map_or_else(|| record.clone(), |(updated, _)| updated)
}

pub fn anchor_of(record: &Value) -> Anchor {
    serde_json::from_value(record["anchor"].clone()).unwrap()
}

pub fn state_of(record: &Value) -> &str {
    record["anchor_state"].as_str().unwrap_or("attached")
}

/// How many comments are followed, for each kind of edit.
pub const FOLLOWED: usize = 1000;
/// Through how many commits.
pub const COMMITS: usize = 6;

/// The index of the commit that removes the text of a comment: after some edits near it, and
/// before others.
pub fn removed_in(rng: &mut Rng) -> usize {
    rng.pick(2..COMMITS - 1)
}

/// What became of comments over several commits.
#[derive(Default)]
pub struct Course {
    comments: usize,
    /// How many were stale or orphaned after a commit, although their text was still there.
    flagged: usize,
    /// How many of those a comment made just before that commit would not have been.
    added_up: usize,
    /// How many are on their text, stale, orphaned and on other text after the last commit.
    at_end: [usize; 4],
    /// How many are on their text after it in a copy of the document that gets all of them in
    /// one pull.
    right_at_once: usize,
    /// How many records were written, for all of them.
    records: usize,
}

impl Course {
    pub fn comments(&self) -> usize {
        self.comments
    }

    /// Follow a comment on `spans[0]` of `texts[0]` through the other texts. `spans` has
    /// where its text is in each, or `None` once that was removed.
    pub fn follow(&mut self, texts: &[String], spans: &[Option<Range<usize>>]) {
        let comment = |i: usize| -> Value {
            let at = spans[i].clone().unwrap();
            let anchor = build_anchor(&texts[i], &format!("rev{i}"), at.start, at.end);
            json!({ "id": "c", "type": "comment", "status": "active", "anchor": anchor })
        };
        let is_right = |record: &Value, i: usize| {
            let anchor = anchor_of(record);
            let is_there = |at: &Range<usize>| anchor.start < at.end && at.start < anchor.end;
            state_of(record) == "attached" && spans[i].as_ref().is_some_and(is_there)
        };
        let mut record = comment(0);
        let mut is_flagged = false;
        for i in 1..texts.len() {
            let rev = format!("rev{i}");
            if let Some(updated) = update(&record, &texts[i], &rev) {
                record = updated;
                self.records += 1;
            }
            // One that is attached to another copy isn't flagged: nobody is told.
            if spans[i].is_some() && state_of(&record) != "attached" && !is_flagged {
                is_flagged = true;
                self.flagged += 1;
                let is_new_right = is_right(&commit(&comment(i - 1), &texts[i], &rev), i);
                self.added_up += usize::from(is_new_right);
            }
        }
        let last = texts.len() - 1;
        let at_once = pull(&comment(0), texts);
        assert_eq!(at_once, record, "{texts:?}");
        self.right_at_once += usize::from(is_right(&at_once, last));
        self.comments += 1;
        let end = match state_of(&record) {
            "attached" if is_right(&record, last) => 0,
            "stale" => 1,
            "orphaned" => 2,
            _ => 3,
        };
        self.at_end[end] += 1;
    }

    /// Comments | flagged | of those, because edits added up | at the end: right, stale,
    /// orphaned, **wrong** | records | right at the end, if all commits came in one pull.
    pub fn row(&self, name: &str) -> String {
        let [right, stale, orphaned, wrong] = self.at_end;
        format!(
            "| {name} | {} | {} | {} | {right} | {stale} | {orphaned} | {wrong} | {} | {} |\n",
            self.comments, self.flagged, self.added_up, self.records, self.right_at_once
        )
    }
}

/// SplitMix64: a fixed sequence for a seed, whatever the version of a dependency.
pub struct Rng(u64);

impl Rng {
    /// The sequence for `name`, so that adding an edit doesn't change the others.
    pub fn new(name: &str) -> Rng {
        let seed = 74; // The issue that asked for the first of these counts.
        Rng(name.bytes().fold(seed, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
        }))
    }

    /// A number in `range`, which must not be empty.
    pub fn pick(&mut self, range: Range<usize>) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        range.start + (z % range.len() as u64) as usize
    }

    pub fn of<T: Copy>(&mut self, items: &[T]) -> Option<T> {
        (!items.is_empty()).then(|| items[self.pick(0..items.len())])
    }
    #[allow(dead_code)] // Only for tables.
    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.pick(0..i + 1));
        }
    }
}
