//! Finds the text of a rejected suggestion, to accept the suggestion after all (spec
//! Section 16.1). Only pending ones are re-anchored (Section 14.9), so the anchor of a
//! rejected one can be for an older revision.

use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::ops::Range;

use crate::anchor::build_anchor;
use crate::edit::{moved_span, usv_range_to_bytes};
use crate::graph::ancestors_with;
use crate::objects::Anchor;
use crate::reanchor::{
    made_on, matches_up_to_two, normalize_ws, reanchor, AnchorState, AnchoredText, UnsureAnchor,
};

/// Why [`locate_rejected`] can't tell which text a suggestion would replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NotCertain {
    #[error("the text the suggestion replaces is no longer in the document")]
    Gone,
    #[error(
        "the text the suggestion replaces is in the document more than once, \
         and it isn't certain which one is meant"
    )]
    Repeated,
    #[error(
        "the text the suggestion replaces was in the document more than once, \
         and what is left may be a copy of it"
    )]
    WasRepeated,
    #[error(
        "the text the suggestion replaces, or the text around it, was edited, \
         and what looks like it now may be other text"
    )]
    Edited,
    #[error(
        "the suggestion was made on text that differs from what was committed, \
         such as a file with uncommitted changes or other line endings"
    )]
    Uncommitted,
    #[error("the current revision isn't based on the one the suggestion was made on")]
    NotBasedOn,
    #[error("some of the revisions since the suggestion was made aren't here or can't be read")]
    MissingRevision,
    #[error("the document has changed too often since the suggestion was made")]
    TooManyRevisions,
}

/// How much text [`locate_rejected`] compares at most, in bytes, as the caller can hold the
/// document's lock. It usually takes less than a second, but can take 20 if each revision
/// changed most lines of a long document.
const MAX_COMPARED: usize = 10_000_000;

/// How much each revision that is read counts towards [`MAX_COMPARED`] besides its text.
const REVISION_COST: usize = 500;

/// Where the text that a rejected suggestion replaces is in `HEAD`, as a byte range, and
/// the anchor for it there. An error if it isn't certain that it is the text `anchor`
/// was made for: that is never guessed.
///
/// `head` is the ID and the text of `HEAD`. `raw` is the file with that text, as the
/// offsets of an anchor that names `HEAD` can be for that, or empty if there is none.
/// `parents` and `text_of` return the parents and the text of a revision, or `None` if
/// it isn't here or can't be read.
///
/// If the text was edited since, comparing it with that of the anchor's revision isn't
/// enough: when a copy was added and then the original removed, it looks as if something
/// was inserted before the original. So the text is followed through all revisions in
/// between. Each must have it once, ignoring whitespace, and each step must have kept it
/// ([`moved_span`]). If a side of a merge branched off before the anchor's revision, the
/// text must also have been kept from there to the anchor's revision, or that side can have
/// other text. If a merge has it from only some of its parents, its block must be as it was
/// there, or the merge can have put it into other text. Re-anchoring must also find it, and
/// not make it STALE (Section 16.2).
///
/// Only if the anchor names `HEAD` do its offsets decide which text it is.
///
/// A copy that replaced the original in a single revision can look like text that only
/// moved, and can't be told from it.
pub fn locate_rejected(
    anchor: &Anchor,
    head: (&str, &str),
    raw: &str,
    parents: impl Fn(&str) -> Option<Vec<String>>,
    text_of: impl Fn(&str) -> Option<String>,
) -> Result<(Anchor, Range<usize>), NotCertain> {
    let (head, text) = head;
    if anchor.rev == head {
        return match AnchoredText::new(text, raw, Some(text)).locate(anchor) {
            Ok(Some(at)) => {
                let is_for_raw = place_in(text, anchor) != Some(at.clone());
                let now = if is_for_raw {
                    anchor_at(text, head, &at)
                } else {
                    anchor.clone()
                };
                Ok((now, at))
            }
            Ok(None) => Err(NotCertain::Gone),
            Err(UnsureAnchor::Repeated) => Err(NotCertain::Repeated),
            Err(UnsureAnchor::Edited) => Err(NotCertain::Uncommitted),
        };
    }

    let original = text_of(&anchor.rev).ok_or(NotCertain::MissingRevision)?;
    if original.len() + text.len() > MAX_COMPARED {
        return Err(NotCertain::TooManyRevisions);
    }
    let was = place_in(&original, anchor).ok_or(NotCertain::Uncommitted)?;
    let at = only_match(text, &anchor.exact)?;
    let now = reanchor(anchor, text, head);
    let found = usv_range_to_bytes(text, now.anchor.start, now.anchor.end);
    if now.state != AnchorState::Attached || found != Some((at.start, at.end)) {
        return Err(NotCertain::Edited);
    }
    let head = (head, text);
    let start = follow_back(anchor, head, at.clone(), parents, text_of, MAX_COMPARED)?;
    if start != was {
        return Err(NotCertain::Edited);
    }
    Ok((now.anchor, at))
}

/// Follow the anchored text from `at` in `HEAD` back to the anchor's revision, through all
/// revisions in between, unless more than `max_compared` bytes have to be compared. Returns
/// where it is there.
fn follow_back(
    anchor: &Anchor,
    (head, text): (&str, &str),
    at: Range<usize>,
    parents: impl Fn(&str) -> Option<Vec<String>>,
    text_of: impl Fn(&str) -> Option<String>,
    max_compared: usize,
) -> Result<Range<usize>, NotCertain> {
    let left = Cell::new(max_compared);
    let spend = |cost: usize| {
        let now = left.get().checked_sub(cost);
        left.set(now.ok_or(NotCertain::TooManyRevisions)?);
        Ok(())
    };
    let known_parents = |rev: &str| {
        spend(REVISION_COST)?;
        Ok(parents(rev))
    };
    let parents = |rev: &str| known_parents(rev)?.ok_or(NotCertain::MissingRevision);
    let read = |rev: &str| {
        let text = text_of(rev).ok_or(NotCertain::MissingRevision)?;
        spend(text.len())?;
        Ok(text)
    };
    // The anchor's revision and its ancestors that are here. Without a merge, the walk gets
    // to that revision before any of those, or never does.
    let mut before: Option<HashSet<String>> = None;
    let mut origin = None;
    // Those before the anchor's revision that a side with the text branched off from.
    let mut forks = HashSet::new();
    let mut seen = HashSet::new();
    let mut found = vec![(head.to_string(), text.to_string(), at)];
    while let Some((rev, text, at)) = found.pop() {
        let mut is_new = true;
        let mut is_added = false;
        let mut is_same_block = true;
        let parents = parents(&rev)?;
        let is_merge = parents.len() > 1;
        if parents.is_empty() && before.is_none() {
            return Err(NotCertain::NotBasedOn);
        }
        if is_merge && before.is_none() {
            before = Some(ancestors_with(&anchor.rev, |rev| {
                Ok(known_parents(rev)?.unwrap_or_default())
            })?);
        }
        for parent in parents {
            let older = read(&parent)?;
            let was = match only_match(&older, &anchor.exact) {
                Ok(was) => was,
                // A merge can have it from its other parent.
                Err(NotCertain::Gone) => {
                    is_added = true;
                    continue;
                }
                Err(_) => return Err(NotCertain::WasRepeated),
            };
            is_new = false;
            if moved_span(&older, &text, was.clone()) != Some(at.clone()) {
                return Err(NotCertain::Edited);
            }
            is_same_block &= !is_merge || block_around(&older, &was) == block_around(&text, &at);
            if parent == anchor.rev {
                origin = Some((older, was));
            } else if before
                .as_ref()
                .is_some_and(|before| before.contains(&parent))
            {
                forks.insert(parent);
            } else if seen.insert(parent.clone()) {
                found.push((parent, older, was));
            }
        }
        // This revision added the text, so it is other text like the original. A merge can
        // do that too, with words of both sides.
        // It can also put the text of one side into a block of the other.
        if is_new || (is_added && !is_same_block) {
            return Err(NotCertain::Edited);
        }
    }

    let (original, start) = origin.ok_or(NotCertain::NotBasedOn)?;
    let mut found = VecDeque::from([(anchor.rev.clone(), original, start.clone())]);
    while !forks.is_empty() {
        // If there is none left, a fork has other text than the original.
        let (rev, text, at) = found.pop_front().ok_or(NotCertain::Edited)?;
        for parent in parents(&rev)? {
            let older = read(&parent)?;
            let Ok(was) = only_match(&older, &anchor.exact) else {
                continue;
            };
            let is_kept = moved_span(&older, &text, was.clone()) == Some(at.clone());
            if is_kept && seen.insert(parent.clone()) {
                forks.remove(&parent);
                found.push_back((parent, older, was));
            }
        }
    }
    Ok(start)
}

/// An anchor for the text at the byte range `at`.
fn anchor_at(text: &str, rev: &str, at: &Range<usize>) -> Anchor {
    let offset = |byte: usize| text[..byte].chars().count();
    build_anchor(text, rev, offset(at.start), offset(at.end))
}

/// What is around the byte range `at` in its block, as far as an anchor stores it, ignoring
/// differences in whitespace.
fn block_around(text: &str, at: &Range<usize>) -> [String; 2] {
    let anchor = anchor_at(text, "", at);
    [anchor.prefix, anchor.suffix].map(|side| normalize_ws(side.trim()))
}

/// The byte range at the anchor's offsets in `text`, that of its revision, if its text is
/// there. When only whitespace in the text changed, re-anchoring kept `exact` as it was
/// (Section 14.2b).
fn place_in(text: &str, anchor: &Anchor) -> Option<Range<usize>> {
    let (start, end) = usv_range_to_bytes(text, anchor.start, anchor.end)?;
    let exact = text[start..end].to_string();
    if normalize_ws(&exact) != normalize_ws(&anchor.exact) {
        return None;
    }
    let as_there = Anchor {
        exact,
        ..anchor.clone()
    };
    made_on(text, &as_there)
}

/// The only place where `exact` occurs in `text`, ignoring differences in whitespace.
fn only_match(text: &str, exact: &str) -> Result<Range<usize>, NotCertain> {
    match matches_up_to_two(text, exact).as_slice() {
        [] => Err(NotCertain::Gone),
        [only] => Ok(only.clone()),
        _ => Err(NotCertain::Repeated),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::three_way_merge_with_auto_resolve;

    /// An anchor on the first `exact` in `text`, which revision `rev` has.
    fn anchor_on(text: &str, rev: &str, exact: &str) -> Anchor {
        let start = text[..text.find(exact).unwrap()].chars().count();
        build_anchor(text, rev, start, start + exact.chars().count())
    }

    /// Revisions with their ID, parents and text. The last one is `HEAD`.
    type History<'a> = [(&'a str, &'a [&'a str], &'a str)];

    fn locate(history: &History, anchor: &Anchor) -> Result<(Anchor, Range<usize>), NotCertain> {
        let (head, _, text) = *history.last().unwrap();
        let find = |rev: &str| history.iter().find(|(id, ..)| *id == rev);
        let parents = |rev: &str| {
            let (_, parents, _) = find(rev)?;
            Some(parents.iter().map(|id| id.to_string()).collect())
        };
        let text_of = |rev: &str| Some(find(rev)?.2.to_string());
        locate_rejected(anchor, (head, text), "", parents, text_of)
    }

    /// Where the first `exact` of `texts[0]` is in the last of `texts`, each committed on the
    /// one before.
    fn follow(texts: &[&str], exact: &str) -> Result<(Anchor, Range<usize>), NotCertain> {
        let ids: Vec<String> = (0..texts.len()).map(|i| i.to_string()).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let history: Vec<_> = (0..texts.len())
            .map(|i| (ids[i], &ids[i.saturating_sub(1)..i], texts[i]))
            .collect();
        locate(&history, &anchor_on(texts[0], "0", exact))
    }

    #[test]
    fn text_that_was_kept_is_found() {
        for (texts, exact, before) in [
            // HEAD is still the anchor's revision.
            (&["Fox\n\nCat\n"][..], "Fox", ""),
            // Two copies, but the text is as it was.
            (&["Cat\n\nFox\n\nCat\n"], "Cat", ""),
            // It moved down, and what is next to it was edited.
            (
                &[
                    "Écoute 🦊: 10 €.\n",
                    "Été 🧦\n\nÉcoute 🦊: 10 €.\n",
                    "Été 🧦\n\nÉcoute 🦊: 10 £.\n",
                ],
                "10",
                "Été 🧦\n\nÉcoute 🦊: ",
            ),
            // Wrapped differently.
            (
                &["The quick fox ran.\n", "The quick\nfox ran.\n\nMore.\n"],
                "quick fox",
                "The ",
            ),
        ] {
            let (anchor, at) = follow(texts, exact).unwrap();
            let head = texts[texts.len() - 1];
            assert_eq!(at.start, before.len(), "{texts:?}");
            assert!(head.starts_with(before));
            assert_eq!(crate::reanchor::normalize_ws(&head[at.clone()]), exact);
            // The anchor is for HEAD, and in characters.
            assert_eq!(anchor.rev, (texts.len() - 1).to_string());
            let bytes = usv_range_to_bytes(head, anchor.start, anchor.end);
            assert_eq!(bytes, Some((at.start, at.end)));
            assert_eq!(anchor.exact, exact);
        }
    }

    /// While the suggestion was pending, its text was wrapped differently. Re-anchoring keeps
    /// `exact` then, so it isn't what is at the offsets.
    #[test]
    fn text_that_was_wrapped_before_the_rejection_is_found() {
        let texts = [
            "The quick fox ran.\n",
            "New.\n\nThe quick\nfox ran.\n",
            "New.\n\nThe quick\nfox ran.\n\nMore.\n",
            "The quick fox ran.\n\nMore.\n",
        ];
        for exact in ["quick fox", "The quick fox ran.", " quick fox "] {
            let made = anchor_on(texts[0], "0", exact);
            let wrapped = reanchor(&made, texts[1], "1");
            assert_eq!(wrapped.state, AnchorState::Attached);
            assert_eq!(wrapped.anchor.exact, exact);
            for (head, before) in [(1, "New.\n\n"), (2, "New.\n\n"), (3, "")] {
                let ids = ["0", "1", "2", "3"];
                let history: Vec<_> = (0..=head)
                    .map(|i| (ids[i], &ids[i.saturating_sub(1)..i], texts[i]))
                    .collect();
                let (now, at) = locate(&history, &wrapped.anchor).unwrap();
                let start = before.len() + texts[0].find(exact).unwrap();
                assert_eq!(at, start..start + exact.len(), "{exact:?} {head}");
                assert_eq!((now.start, now.end), (at.start, at.end));
                assert_eq!(now.exact, exact);
            }
        }
        // Other words at the offsets are still other text.
        let mut other = anchor_on(texts[0], "0", "quick fox");
        other.exact = "quick cat".into();
        let history = [
            ("0", &[][..], texts[0]),
            ("1", &["0"], "The quick cat ran.\n"),
        ];
        assert_eq!(
            locate(&history, &other).unwrap_err(),
            NotCertain::Uncommitted
        );
    }

    #[test]
    fn text_that_may_be_other_text_is_not_found() {
        use NotCertain::*;
        for (texts, exact, why) in [
            // It was edited or removed.
            (&["Cost: 10.\n", "Cost: 12.\n"][..], "10", Gone),
            (&["Fox\n\nCat\n", "Cat\n"], "Fox", Gone),
            // It is now part of a longer number.
            (&["Cost: $10\n", "Cost: $100\n"], "10", Edited),
            // There is a second copy, or were two all along.
            (&["Fox\n\nCat\n", "Fox\n\nCat\n\nFox\n"], "Fox", Repeated),
            (
                &["Fox\n\nCat\n", "Fox\n\nCat\n\nThe Fox\n"],
                "Fox",
                Repeated,
            ),
            (&["a b\n\nCat\n", "a b\n\nCat\n\na\nb\n"], "a b", Repeated),
            (&["Fox\n\nFox\n", "Fox\n\nFox\n\nCat\n"], "Fox", Repeated),
            // One of two copies was removed.
            (&["Fox\n\nFox\n", "Cat\n\nFox\n"], "Fox", WasRepeated),
            // A copy was made, and then the original removed. The first and the last look
            // as if something was inserted before it.
            (
                &["Fox\n", "Fox\n\nNew\n\nFox\n", "New\n\nFox\n"],
                "Fox",
                WasRepeated,
            ),
            (
                &[
                    "A 10.\nB.\n\nCat\n",
                    "A 10.\nB.\n\nCat\n\nA 10.\nB.\n",
                    "Cat\n\nA 10.\nB.\n",
                ],
                "10",
                WasRepeated,
            ),
            // Also if the whole text is as it was.
            (&["Fox\n", "Fox\n\nFox\n", "Fox\n"], "Fox", WasRepeated),
            (&["Fox\n", "Dog\n", "Fox\n"], "Fox", Edited),
            // The original was edited or removed, and then there was other text like it.
            (
                &[
                    "Limit: 10\n\nCat\n",
                    "Limit: 12\n\nCat\n",
                    "Limit: 12\n\nLimit: 10\n\nCat\n",
                ],
                "10",
                Edited,
            ),
            (
                &["Fox\n\nCat\n", "Cat\n", "Dog\n\nFox\n\nCat\n"],
                "Fox",
                Edited,
            ),
            // All in one revision.
            (
                &["Fox\n\nCat\n\nEel\n", "Cat\n\nEel\n\nFox\n"],
                "Fox",
                Edited,
            ),
        ] {
            assert_eq!(follow(texts, exact).unwrap_err(), why, "{texts:?}");
        }
    }

    #[test]
    fn text_is_followed_through_merges() {
        use NotCertain::*;
        let (base, original) = ("Fox\n", "Fox\n\nCat\n");
        for (history, expected) in [
            // The other side never had the text, or kept it.
            (
                &[
                    ("base", &[][..], "Eel\n"),
                    ("made", &["base"], "Fox\n\nEel\n"),
                    ("side", &["base"], "Eel\n\nDog\n"),
                    ("head", &["made", "side"], "Fox\n\nEel\n\nDog\n"),
                ][..],
                Ok(0..3),
            ),
            (
                &[
                    ("base", &[], base),
                    ("made", &["base"], original),
                    ("side", &["base"], "New\n\nFox\n"),
                    ("head", &["made", "side"], "New\n\nFox\n\nCat\n"),
                ],
                Ok(5..8),
            ),
            // What is before the anchor's revision needn't be here.
            (
                &[
                    ("made", &["gone"], original),
                    ("head", &["made"], "New\n\nFox\n\nCat\n"),
                ],
                Ok(5..8),
            ),
            // Both sides are based on the anchor's revision.
            (
                &[
                    ("made", &[], original),
                    ("a", &["made"], "New\n\nFox\n\nCat\n"),
                    ("b", &["made"], "Fox\n\nCat\n\nDog\n"),
                    ("head", &["a", "b"], "New\n\nFox\n\nCat\n\nDog\n"),
                ],
                Ok(5..8),
            ),
            // On the other side, the original was replaced by a copy.
            (
                &[
                    ("base", &[], base),
                    ("made", &["base"], original),
                    ("copied", &["base"], "Fox\n\nNew\n\nFox\n"),
                    ("side", &["copied"], "New\n\nFox\n"),
                    ("head", &["made", "side"], "New\n\nFox\n\nCat\n"),
                ],
                Err(WasRepeated),
            ),
            (
                &[
                    ("base", &[], base),
                    ("made", &["base"], original),
                    ("edited", &["base"], "Fix\n"),
                    ("side", &["edited"], "Fix\n\nFox\n"),
                    ("head", &["side", "made"], "Fix\n\nFox\n\nCat\n"),
                ],
                Err(Edited),
            ),
            // That side branched off before the original was written, from text like it.
            (
                &[
                    ("base", &[], "- Alice pays 12.\n- Bob pays 20.\n"),
                    ("removed", &["base"], "- Alice pays 12.\n"),
                    ("made", &["removed"], "- Alice pays 20.\n"),
                    ("side", &["base"], "- Bob pays 20.\n"),
                    ("head", &["made", "side"], "- Bob pays 20.\n"),
                ],
                Err(Edited),
            ),
            // One path from there to the original has the text, but the other doesn't.
            (
                &[
                    ("base", &[], base),
                    ("edited", &["base"], "Fix\n"),
                    ("kept", &["base"], "Fox\n\nEel\n"),
                    ("made", &["edited", "kept"], "Fox\n\nCat\n\nEel\n"),
                    ("side", &["base"], "New\n\nFox\n"),
                    ("head", &["made", "side"], "New\n\nFox\n\nCat\n\nEel\n"),
                ],
                Ok(5..8),
            ),
            // The other side has text like it, but its own.
            (
                &[
                    ("made", &[], original),
                    ("other", &[], "New\n\nFox\n"),
                    ("head", &["made", "other"], "New\n\nFox\n\nCat\n"),
                ],
                Err(Edited),
            ),
            // HEAD isn't based on the anchor's revision.
            (
                &[
                    ("base", &[], base),
                    ("made", &["base"], original),
                    ("head", &["base"], "New\n\nFox\n"),
                ],
                Err(NotBasedOn),
            ),
            // Not all revisions are here.
            (
                &[
                    ("made", &[], original),
                    ("head", &["gone"], "New\n\nFox\n\nCat\n"),
                ],
                Err(MissingRevision),
            ),
            (&[("head", &[], original)], Err(MissingRevision)),
        ] {
            let made = history.iter().find(|(id, ..)| *id == "made");
            let text = made.map_or(original, |(.., text)| text);
            let exact = if text.contains("Fox") { "Fox" } else { "20" };
            let found = locate(history, &anchor_on(text, "made", exact));
            assert_eq!(found.map(|(_, at)| at), expected, "{history:?}");
        }
    }

    /// `verso merge` combines the words of both sides, so a merge can have the text though
    /// neither side does.
    #[test]
    fn text_that_a_merge_made_is_other_text() {
        let made = "A costs ten euros now.\n\nEnd.\n";
        let changed = "B costs 10 EUR now.\n\nEnd.\n";
        let (a, b) = (
            changed.replace("10", "ten"),
            changed.replace("EUR", "euros"),
        );
        let kept = made.replace("End", "The end");
        let merge = |base: &str, ours: &str, theirs: &str| {
            let (at, later) = ("2026-01-01T00:00:00Z", "2026-01-02T00:00:00Z");
            three_way_merge_with_auto_resolve(base, ours, theirs, "a", "b", at, later, true).0
        };
        let merged = merge(changed, &a, &b);
        assert_eq!(merged, "B costs ten euros now.\n\nEnd.\n");
        // This also has the original.
        let both = merge(made, &merged, &kept);
        assert_eq!(both, "B costs ten euros now.\n\nThe end.\n");

        let history = [
            ("made", &[][..], made),
            ("changed", &["made"], changed),
            ("a", &["changed"], &a),
            ("b", &["changed"], &b),
            ("merged", &["a", "b"], &merged),
            ("kept", &["made"], &kept),
            ("both", &["merged", "kept"], &both),
        ];
        let anchor = anchor_on(made, "made", "ten euros");
        for head in [5, 7] {
            let found = locate(&history[..head], &anchor);
            assert_eq!(found.unwrap_err(), NotCertain::Edited, "{head}");
        }
    }

    /// One side deletes the original's block and the other the block next to it, and the
    /// merge puts the original's words into that.
    #[test]
    fn text_that_a_merge_put_into_another_block_is_not_found() {
        for gap in ["\n", "\n\n"] {
            let (al, bob) = ("Alice pays 20.", "Bob pays 10.");
            let made = format!("{al}{gap}{bob}\n");
            let (a, b) = (format!("{al}\n"), format!("{bob}\n"));
            for merged in ["Bob pays 20.\n", "Bob\npays 20.\n"] {
                let history = [
                    ("made", &[][..], &made[..]),
                    ("a", &["made"], &a),
                    ("b", &["made"], &b),
                    ("head", &["a", "b"], merged),
                ];
                let found = locate(&history, &anchor_on(&made, "made", "20"));
                assert_eq!(found.unwrap_err(), NotCertain::Edited, "{history:?}");
            }
        }
        // `verso merge` does this.
        let (base, a, b) = (
            "- Alice pays 10.\n",
            "- Alice pays 20.\n",
            "- Carol pays 10.\n",
        );
        let (at, later) = ("2026-01-01T00:00:00Z", "2026-01-02T00:00:00Z");
        let merged = three_way_merge_with_auto_resolve(base, a, b, "a", "b", at, later, true).0;
        assert_eq!(merged, "- Carol pays 20.\n");
        let history = [
            ("base", &[][..], base),
            ("a", &["base"], a),
            ("b", &["base"], b),
            ("head", &["a", "b"], &merged),
        ];
        let found = locate(&history, &anchor_on(a, "a", "20"));
        assert_eq!(found.unwrap_err(), NotCertain::Edited);
    }

    /// What is before the anchor's revision is only read if there was a merge since.
    #[test]
    fn older_revisions_are_only_read_for_a_merge() {
        let text = "Fox\n";
        let find = |merge: bool, older: usize| {
            let parents = |rev: &str| {
                Some(match rev {
                    "head" if merge => vec!["made".to_string(), "side".into()],
                    "head" => vec!["made".into()],
                    "made" | "side" => vec![older.to_string()],
                    "0" => vec![],
                    n => {
                        assert!(merge);
                        vec![(n.parse::<usize>().unwrap() - 1).to_string()]
                    }
                })
            };
            let head = ("head", "Fox\n\nCat\n");
            let anchor = anchor_on(text, "made", "Fox");
            locate_rejected(&anchor, head, "", parents, |_| Some(text.into())).map(|(_, at)| at)
        };
        let many = MAX_COMPARED / REVISION_COST;
        assert_eq!(find(false, many), Ok(0..3));
        assert_eq!(find(true, many / 2), Ok(0..3));
        assert_eq!(find(true, many), Err(NotCertain::TooManyRevisions));
    }

    #[test]
    fn a_long_document_is_not_searched() {
        let text = format!("Fox\n\n{}\n", "a".repeat(MAX_COMPARED / 2));
        let head = format!("{text}\nMore.\n");
        let anchor = Anchor {
            rev: "made".into(),
            ..anchor_on("Fox\n", "made", "Fox")
        };
        let found = locate(
            &[("made", &[][..], &text), ("head", &["made"], &head)],
            &anchor,
        );
        assert_eq!(found.unwrap_err(), NotCertain::TooManyRevisions);
    }

    /// The editor makes anchors on the file, naming HEAD.
    #[test]
    fn an_anchor_made_on_the_file_is_found_only_in_that_text() {
        let (text, raw) = ("Cat\n\nFox\n", "Cat\r\n\r\nFox\r\n");
        let on_file = anchor_on(raw, "head", "Fox");
        assert_eq!(on_file.start, 7);
        let locate_in = |raw: &str, anchor: &Anchor| {
            let head = ("head", text);
            locate_rejected(anchor, head, raw, |_| Some(vec![]), |_| None)
                .map(|(now, at)| (now.start, at))
        };
        // The anchor that is returned is for the committed text.
        assert_eq!(locate_in(raw, &on_file), Ok((5, 5..8)));

        // The text was there twice, and the copy wasn't committed.
        let copy = Anchor {
            start: 10,
            end: 13,
            ..anchor_on(text, "head", "Fox")
        };
        assert_eq!(locate_in(text, &copy), Err(NotCertain::Uncommitted));
        let history = [
            ("head", &[][..], text),
            ("new", &["head"], "Cat\n\nFox\n\nEel\n"),
        ];
        assert_eq!(
            locate(&history, &copy).unwrap_err(),
            NotCertain::Uncommitted
        );
    }

    #[test]
    fn a_long_history_is_not_followed_to_its_end() {
        let texts = ["Fox\n", "Fox\n\na\n", "Fox\n\nb\n"];
        let follow = |max_compared| {
            follow_back(
                &anchor_on(texts[0], "0", "Fox"),
                ("2", texts[2]),
                0..3,
                |rev| {
                    Some(
                        rev.parse::<usize>()
                            .unwrap()
                            .checked_sub(1)
                            .map(|n| n.to_string())
                            .into_iter()
                            .collect(),
                    )
                },
                |rev| Some(texts[rev.parse::<usize>().unwrap()].to_string()),
                max_compared,
            )
        };
        // The parents of two revisions, and the texts of those.
        let len = 2 * REVISION_COST + texts[0].len() + texts[1].len();
        assert_eq!(follow(len), Ok(0..3));
        assert_eq!(follow(len - 1), Err(NotCertain::TooManyRevisions));
    }

    /// Edits a document at random, one paragraph in each revision, while keeping track of
    /// which paragraph the suggestion was made on. Whatever is found has to be that.
    #[test]
    fn no_other_paragraph_is_ever_found() {
        const WORDS: [&str; 6] = ["Limit: 10", "Limit: 12", "Fox", "Fox 10", "Cat\nEel", "A"];
        let mut state = 7u64;
        let mut random = |below: usize| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize % below
        };
        let (mut kept, mut refused) = (0, 0);
        for round in 0..4_000 {
            let mut next = 0;
            let mut new = |text: &str| {
                next += 1;
                (next, text.to_string())
            };
            let mut doc: Vec<_> = (0..1 + random(4)).map(|_| new(WORDS[random(6)])).collect();
            let text_of = |doc: &[(i32, String)]| {
                let texts: Vec<&str> = doc.iter().map(|(_, text)| text.as_str()).collect();
                texts.join("\n\n") + "\n"
            };
            let made_on = random(doc.len());
            let original = doc[made_on].clone();
            let start: usize = doc[..made_on].iter().map(|(_, text)| text.len() + 2).sum();
            let mut texts = vec![text_of(&doc)];
            for _ in 0..1 + random(4) {
                let (at, to) = (random(doc.len()), random(doc.len() + 1));
                match random(5) {
                    0 => doc.insert(to, new(WORDS[random(6)])),
                    1 => doc.insert(to, new(&doc[at].1.clone())),
                    2 if doc.len() > 1 => drop(doc.remove(at)),
                    3 => {
                        // The same words again aren't an edit.
                        let edited = new(WORDS[random(6)]);
                        if edited.1 != doc[at].1 {
                            doc[at] = edited;
                        }
                    }
                    _ => {
                        let moved = doc.remove(at);
                        doc.insert(to.min(doc.len()), moved);
                    }
                }
                texts.push(text_of(&doc));
            }
            let anchor = build_anchor(&texts[0], "0", start, start + original.1.len());
            let history: Vec<(String, Vec<String>, String)> = (0..texts.len())
                .map(|i| {
                    let parents = i.checked_sub(1).map(|i| i.to_string());
                    (
                        i.to_string(),
                        parents.into_iter().collect(),
                        texts[i].clone(),
                    )
                })
                .collect();
            let head = history.last().unwrap();
            let find = |rev: &str| history.iter().find(|(id, ..)| id == rev);
            let found = locate_rejected(
                &anchor,
                (&head.0, &head.2),
                "",
                |rev| Some(find(rev)?.1.clone()),
                |rev| Some(find(rev)?.2.clone()),
            );
            let Ok((_, at)) = found else {
                refused += 1;
                continue;
            };
            kept += 1;
            let index = doc.iter().position(|(id, _)| *id == original.0);
            let index = index.unwrap_or_else(|| panic!("{round}: {texts:?}"));
            let now: usize = doc[..index].iter().map(|(_, text)| text.len() + 2).sum();
            assert_eq!(at, now..now + original.1.len(), "{round}: {texts:?}");
        }
        assert!(kept > 300 && refused > 300, "{kept} {refused}");
    }
}
