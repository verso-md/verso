//! Checks `verso_core::follow` in random histories with merges, against the rule of spec
//! §14.10 written down in the simplest way.

#[allow(dead_code)]
mod anchoring;

use std::collections::HashSet;

use anchoring::Rng;
use serde_json::{json, Value};
use verso_core::anchor::build_anchor;
use verso_core::follow::follow;
use verso_core::objects::Anchor;
use verso_core::reanchor::reanchor_all_comments;

struct Rev {
    id: String,
    parents: Vec<usize>,
    text: String,
}

const WORDS: &[&str] = &["the", "cost", "is", "ten", "now", "and", "limit"];

/// A history in which each revision is after its parents. Its texts are short and have few
/// words, so that the anchored ones are often repeated, removed and put back.
fn history(rng: &mut Rng) -> Vec<Rev> {
    let mut words: Vec<Vec<&str>> = vec![(0..12).map(|_| rng.of(WORDS).unwrap()).collect()];
    let mut parents: Vec<Vec<usize>> = vec![Vec::new()];
    for i in 1..rng.pick(4..14) {
        let parent = rng.pick(i.saturating_sub(3)..i);
        let mut text = words[parent].clone();
        let mut own = vec![parent];
        let other = rng.pick(0..i);
        if other != parent && rng.pick(0..3) == 0 {
            // Half of the one and half of the other will do for a merge.
            let half = text.len() / 2;
            text.truncate(half);
            text.extend(words[other].iter().skip(half));
            own.push(other);
        }
        for _ in 0..rng.pick(0..4) {
            let at = rng.pick(0..text.len());
            match rng.pick(0..3) {
                0 => text.insert(at, rng.of(WORDS).unwrap()),
                1 if text.len() > 6 => _ = text.remove(at),
                _ => text[at] = rng.of(WORDS).unwrap(),
            }
        }
        words.push(text);
        parents.push(own);
    }
    // IDs in no order, to see that ties go by the ID.
    let mut ids: Vec<String> = (0..words.len()).map(|i| format!("{i:02}")).collect();
    for i in (1..ids.len()).rev() {
        ids.swap(i, rng.pick(0..i + 1));
    }
    (ids.into_iter().zip(parents).zip(words))
        .map(|((id, parents), words)| Rev {
            id,
            parents,
            text: words.join(" ") + ".\n",
        })
        .collect()
}

/// Every chain from `from` to `to`, without `from`.
fn chains(revs: &[Rev], from: usize, to: usize) -> Vec<Vec<usize>> {
    if from == to {
        return vec![Vec::new()];
    }
    let mut all = Vec::new();
    for &parent in &revs[to].parents {
        for mut chain in chains(revs, from, parent) {
            chain.push(to);
            all.push(chain);
        }
    }
    all
}

fn ancestors(revs: &[Rev], of: usize) -> HashSet<usize> {
    (0..=of)
        .filter(|&i| !chains(revs, i, of).is_empty())
        .collect()
}

fn anchor_rev(revs: &[Rev], record: &Value) -> usize {
    let id = record["anchor"]["rev"].as_str().unwrap();
    revs.iter().position(|rev| rev.id == id).unwrap()
}

/// `record` at `head`, by the rule. `None` if it can't be there.
fn by_the_rule(revs: &[Rev], record: &Value, head: usize) -> Option<Value> {
    let mut all = chains(revs, anchor_rev(revs, record), head);
    let longest = all.iter().map(Vec::len).max()?;
    all.retain(|chain| chain.len() == longest);
    let ids = |chain: &Vec<usize>| chain.iter().map(|&i| &revs[i].id).collect::<Vec<_>>();
    let chain = all.into_iter().min_by(|a, b| ids(a).cmp(&ids(b)))?;
    let mut now = record.clone();
    now["anchor_state"] = "attached".into();
    for i in chain {
        let updates = reanchor_all_comments(&[now.clone()], &revs[i].text, &revs[i].id);
        now = updates
            .into_iter()
            .next()
            .map_or(now, |(updated, _)| updated);
    }
    Some(now)
}

/// [`follow`], with the records after the first `known` being new.
fn followed(
    revs: &[Rev],
    records: &[Value],
    known: usize,
    old: Option<usize>,
    head: usize,
) -> Vec<Value> {
    let find = |id: &str| revs.iter().find(|rev| rev.id == id);
    let updates = follow(
        records,
        old.map(|i| &revs[i].id[..]),
        |record| !records[..known].contains(record),
        (&revs[head].id, &revs[head].text),
        |id| {
            Some(
                find(id)?
                    .parents
                    .iter()
                    .map(|&i| revs[i].id.clone())
                    .collect(),
            )
        },
        |id| Some(find(id)?.text.clone()),
    );
    let mut records = records.to_vec();
    for (updated, state) in updates {
        let name = format!("{state:?}").to_lowercase();
        assert_eq!(updated["anchor_state"], name);
        let record = records
            .iter_mut()
            .find(|r| r["id"] == updated["id"])
            .unwrap();
        assert_ne!(*record, updated, "only what changes is returned");
        *record = updated;
    }
    records
}

#[test]
fn the_result_is_that_of_the_rule() {
    let mut rng = Rng::new("follow");
    let (mut lost, mut off_the_chain) = (0, 0);
    for _ in 0..1000 {
        let revs = history(&mut rng);
        // One of each kind on every revision.
        let records: Vec<Value> = (0..2 * revs.len())
            .map(|i| {
                let Rev { id, text, .. } = &revs[i / 2];
                let starts: Vec<usize> = (0..text.len())
                    .filter(|&at| at == 0 || text.as_bytes()[at - 1] == b' ')
                    .collect();
                let start = rng.of(&starts).unwrap();
                let len = text[start..].find([' ', '.']).unwrap();
                let anchor = build_anchor(text, id, start, start + len);
                let (kind, status) = [("comment", "active"), ("suggestion", "pending")][i % 2];
                json!({
                    "id": i.to_string(), "type": kind, "status": status, "anchor": anchor,
                    "anchor_state": "attached", "last_modified": "2026-01-01T00:00:00Z",
                })
            })
            .collect();

        let head = revs.len() - 1;
        let old = rng.of(&Vec::from_iter(0..revs.len())).unwrap();
        let (before_old, before) = (ancestors(&revs, old), ancestors(&revs, head));
        if !before.contains(&old) {
            continue;
        }
        let here: Vec<Value> = (records.iter().enumerate())
            .filter(|(i, _)| before_old.contains(&(i / 2)))
            .map(|(_, record)| record.clone())
            .collect();
        let rule = |records: &[Value], head| -> Vec<Value> {
            let all = records.iter().map(|r| by_the_rule(&revs, r, head).unwrap());
            all.collect()
        };
        let at_old = followed(&revs, &here, here.len(), None, old);
        assert_eq!(at_old, rule(&here, old));
        // It doesn't matter for the result that they were at the old HEAD.
        let now = followed(&revs, &at_old, here.len(), Some(old), head);
        assert_eq!(now, rule(&at_old, head));
        assert_eq!(now, followed(&revs, &at_old, here.len(), None, head));
        // Others can come along, for any revision and in any state.
        let mut all = at_old.clone();
        for (i, record) in records.iter().enumerate() {
            if before.contains(&(i / 2)) {
                let mut new = record.clone();
                new["id"] = format!("new {i}").into();
                new["anchor_state"] = ["attached", "stale", "orphaned"][rng.pick(0..3)].into();
                all.push(new);
            }
        }
        let with_new = followed(&revs, &all, at_old.len(), Some(old), head);
        // One that is for HEAD itself stays as it is.
        for (record, was) in with_new.iter().zip(&all) {
            let is_for_head = was["anchor"]["rev"] == revs[head].id;
            let expected = by_the_rule(&revs, was, head).filter(|_| !is_for_head);
            assert_eq!(*record, expected.unwrap_or_else(|| was.clone()));
        }
        // Nothing happens if it is done again.
        assert_eq!(now, followed(&revs, &now, now.len(), Some(head), head));

        // Without merges, it doesn't matter for the annotations either in how many steps
        // the revisions come.
        if revs.iter().all(|rev| rev.parents.len() < 2) {
            assert_eq!(now, rule(&here, head));
        }
        lost += now
            .iter()
            .filter(|r| r["anchor_state"] != "attached")
            .count();
        let is_off = |r: &&Value| {
            let chains = chains(&revs, anchor_rev(&revs, r), head);
            chains.iter().any(|chain| !chain.contains(&old))
        };
        off_the_chain += at_old.iter().filter(is_off).count();
    }
    // The cases that are easy to get wrong do occur.
    assert!(lost > 300 && off_the_chain > 300, "{lost}, {off_the_chain}");
}

const TEXT: &str = "The cost is 20 dollars now.\n";

fn comment_on_20(text: &str, rev: &str) -> Value {
    let start = text.find("20").unwrap();
    let anchor: Anchor = build_anchor(text, rev, start, start + 2);
    json!({ "id": "c", "type": "comment", "status": "active", "anchor": anchor })
}

/// A revision whose text or parents are gone doesn't keep the others from being used.
#[test]
fn what_is_missing_is_left_out() {
    let texts = [
        TEXT,
        "The cost was 20 dollars now.\n",
        "",
        "The cost was 20 euros now.\n",
    ];
    let parents = |id: &str| match id.parse().unwrap() {
        0 => Some(Vec::new()),
        i => Some(vec![(i - 1).to_string()]),
    };
    let text = |id: &str| Some(texts[id.parse::<usize>().unwrap()].to_string());
    let run = |is_there: &dyn Fn(&str) -> bool, has_text: &dyn Fn(&str) -> bool| {
        let updates = follow(
            &[comment_on_20(TEXT, "0")],
            None,
            |_| true,
            ("3", texts[3]),
            |id| parents(id).filter(|_| is_there(id)),
            |id| text(id).filter(|_| has_text(id)),
        );
        updates[0].0["anchor_state"].clone()
    };
    assert_eq!(run(&|_| true, &|id| id != "2"), "attached");
    // It isn't known how to get to the HEAD, so all edits count at once.
    assert_eq!(run(&|id| id != "2", &|_| true), "stale");
    assert_eq!(run(&|_| true, &|id| id != "0"), "stale");
    assert_eq!(run(&|id| id != "3", &|_| true), "stale");

    // The same with a HEAD from before, also if the comment was re-anchored to that.
    for is_new in [true, false] {
        for old_head in ["0", "1", "3"] {
            let updates = follow(
                &[comment_on_20(TEXT, "0")],
                Some(old_head),
                |_| is_new,
                ("3", texts[3]),
                |id| parents(id).filter(|_| id != "3"),
                text,
            );
            let state = &updates[0].0["anchor_state"];
            assert_eq!(state, "stale", "{old_head}, {is_new}");
        }
    }
}

/// A pull of one revision doesn't read the whole history, and one without any doesn't read
/// anything.
#[test]
fn old_revisions_are_not_read() {
    let record = comment_on_20(TEXT, "0");
    let refuse = |id: &str| -> Option<Vec<String>> { panic!("{id} is read") };
    let texts = |id: &str| (id == "98").then(|| TEXT.to_string());
    let same = follow(
        std::slice::from_ref(&record),
        Some("99"),
        |_| false,
        ("99", TEXT),
        refuse,
        |id| panic!("{id} is read"),
    );
    assert!(same.is_empty());
    let parents = |id: &str| {
        (id == "99")
            .then(|| vec!["98".to_string()])
            .or_else(|| refuse(id))
    };
    let next = follow(
        &[record],
        Some("98"),
        |_| false,
        ("99", TEXT),
        parents,
        texts,
    );
    assert!(next.is_empty());
}

#[test]
fn a_parent_can_be_there_twice() {
    let parents = |id: &str| {
        Some(if id == "1" {
            vec!["0".to_string(); 2]
        } else {
            Vec::new()
        })
    };
    let moved = format!("More.\n\n{TEXT}");
    let updates = follow(
        &[comment_on_20(TEXT, "0")],
        None,
        |_| true,
        ("1", &moved),
        parents,
        |_| Some(TEXT.to_string()),
    );
    assert_eq!(updates[0].0["anchor"]["rev"], "1");
}

/// A suggestion that was re-anchored to the old HEAD goes on from there, also if the text of
/// that isn't there.
#[test]
fn the_old_head_can_be_without_a_text() {
    let texts = [
        TEXT,
        "The cost was 20 dollars now.\n",
        "The cost was 20 euros now.\n",
    ];
    let mut record = comment_on_20(TEXT, "0");
    record["type"] = "suggestion".into();
    record["status"] = "pending".into();
    let index = |id: &str| id.parse::<usize>().unwrap();
    let updates = follow(
        &[record],
        Some("0"),
        |_| false,
        ("2", texts[2]),
        |id| {
            Some(
                index(id)
                    .checked_sub(1)
                    .map(|i| i.to_string())
                    .into_iter()
                    .collect(),
            )
        },
        |id| (id != "0").then(|| texts[index(id)].to_string()),
    );
    assert_eq!(updates[0].0["anchor_state"], "attached");
}

/// A new comment for a revision that isn't before the old HEAD doesn't need older ones.
#[test]
fn a_new_comment_reads_no_more_than_it_needs() {
    let mut read = Vec::new();
    let updates = follow(
        &[comment_on_20(TEXT, "98"), comment_on_20(TEXT, "99")],
        Some("98"),
        |_| true,
        ("100", &format!("More.\n\n{TEXT}")),
        |id| {
            read.push(id.to_string());
            Some(vec![(id.parse::<usize>().unwrap() - 1).to_string()])
        },
        |_| Some(TEXT.to_string()),
    );
    assert_eq!(updates.len(), 2);
    assert_eq!(read, ["100", "99"]);
}
