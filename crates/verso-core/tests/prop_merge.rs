//! Property tests for the merge algebra (spec §8, §10, §11.1).
//!
//! Every property runs under both `auto_resolve` settings: §8.3.6 disables
//! strategies 8.3.1–8.3.4 but keeps LWW (§8.3.5), so clean output and the
//! algebraic laws must hold either way.

mod common;

use common::arb_three_way;
use proptest::prelude::*;
use verso_core::merge::{split_words, three_way_merge_with_auto_resolve};

/// A side of a merge: content, rev ID, and `created_at` (the LWW inputs).
#[derive(Debug, Clone)]
struct Side {
    content: String,
    rev: String,
    ts: String,
}

fn merge(base: &str, l: &Side, r: &Side, auto: bool) -> String {
    three_way_merge_with_auto_resolve(
        base, &l.content, &r.content, &l.rev, &r.rev, &l.ts, &r.ts, auto,
    )
    .0
}

fn side(content: &str, rev: &str, ts: &str) -> Side {
    Side {
        content: content.to_string(),
        rev: rev.to_string(),
        ts: ts.to_string(),
    }
}

const TIMESTAMPS: &[&str] = &[
    "2026-01-01T00:00:00Z",
    "2026-01-01T00:00:01Z",
    "2026-06-01T12:00:00Z",
];

fn arb_rev_id() -> impl Strategy<Value = String> {
    "[0-9a-f]{4}"
}

fn arb_ts() -> impl Strategy<Value = String> {
    prop::sample::select(TIMESTAMPS).prop_map(str::to_string)
}

/// `(base, left, right)` plus per-side rev IDs and timestamps. Rev IDs may be
/// equal-timestamped (ties exercise §8.3.5) but are always distinct.
fn arb_merge_input() -> impl Strategy<Value = (String, Side, Side)> {
    (
        arb_three_way(),
        arb_rev_id(),
        arb_rev_id(),
        arb_ts(),
        arb_ts(),
    )
        .prop_filter("rev IDs must differ", |(_, a, b, _, _)| a != b)
        .prop_map(|((base, l, r), lr, rr, lt, rt)| (base, side(&l, &lr, &lt), side(&r, &rr, &rt)))
}

fn has_conflict_marker(s: &str) -> bool {
    s.contains("<<<<<<<") || s.contains("=======") || s.contains(">>>>>>>")
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// §8.4 identity: if one side made no change, the result is the other side.
    #[test]
    fn identity((base, l, r) in arb_merge_input(), auto in any::<bool>()) {
        let unchanged_l = Side { content: base.clone(), ..l.clone() };
        prop_assert_eq!(&merge(&base, &unchanged_l, &r, auto), &r.content);
        let unchanged_r = Side { content: base.clone(), ..r.clone() };
        prop_assert_eq!(&merge(&base, &l, &unchanged_r, auto), &l.content);
    }

    /// §8.1/§8.4 idempotence: both sides made the same change.
    #[test]
    fn idempotence((base, l, r) in arb_merge_input(), auto in any::<bool>()) {
        let same = Side { content: l.content.clone(), ..r.clone() };
        prop_assert_eq!(&merge(&base, &l, &same, auto), &l.content);
    }

    /// §8.3.5/§8.4 commutativity: swapping the sides (and their rev IDs and
    /// timestamps with them) gives byte-identical output, so two clients can
    /// merge the same pair without agreeing on argument order.
    #[test]
    fn commutativity((base, l, r) in arb_merge_input(), auto in any::<bool>()) {
        prop_assert_eq!(merge(&base, &l, &r, auto), merge(&base, &r, &l, auto));
    }

    /// §11.1 clean output: no conflict markers, in either auto-resolve mode.
    #[test]
    fn clean_output((base, l, r) in arb_merge_input(), auto in any::<bool>()) {
        let out = merge(&base, &l, &r, auto);
        prop_assert!(!has_conflict_marker(&out), "markers in {:?}", out);
    }

    /// §8.4 document order: a base line kept by both sides appears in the
    /// output, and kept base lines appear in base order. Base lines here are
    /// unique (`Lk`), and edits only delete, replace, or insert non-`L` text.
    #[test]
    fn unchanged_regions_survive_in_order(
        n in 1usize..10,
        del_l in prop::collection::vec(any::<bool>(), 10),
        del_r in prop::collection::vec(any::<bool>(), 10),
        ins_l in prop::collection::vec(prop::option::of("[a-z]{1,6}"), 10),
        ins_r in prop::collection::vec(prop::option::of("[a-z]{1,6}"), 10),
        auto in any::<bool>(),
    ) {
        let base_lines: Vec<String> = (0..n).map(|i| format!("L{i}")).collect();
        let build = |del: &[bool], ins: &[Option<String>], tag: &str| {
            let mut out = Vec::new();
            for (i, line) in base_lines.iter().enumerate() {
                if let Some(t) = &ins[i] {
                    out.push(format!("{tag}{t}"));
                }
                if !del[i] {
                    out.push(line.clone());
                }
            }
            out.iter().map(|s| format!("{s}\n")).collect::<String>()
        };
        let base: String = base_lines.iter().map(|s| format!("{s}\n")).collect();
        let left = build(&del_l, &ins_l, "l-");
        let right = build(&del_r, &ins_r, "r-");
        let out = merge(&base, &side(&left, "aaaa", TIMESTAMPS[0]), &side(&right, "bbbb", TIMESTAMPS[0]), auto);

        let kept: Vec<&String> = base_lines
            .iter()
            .enumerate()
            .filter(|(i, _)| !del_l[*i] && !del_r[*i])
            .map(|(_, l)| l)
            .collect();
        let out_base_lines: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with('L') && l[1..].chars().all(|c| c.is_ascii_digit()))
            .collect();
        for k in &kept {
            prop_assert!(out_base_lines.contains(&k.as_str()), "{k} missing from {out:?}");
        }
        let idx: Vec<usize> = out_base_lines.iter().map(|l| l[1..].parse().unwrap()).collect();
        prop_assert!(idx.windows(2).all(|w| w[0] < w[1]), "out of order: {out:?}");
    }

    /// §8.3.3 tokenization: split-inclusive on White_Space with whitespace
    /// attached to the preceding token is lossless, for every codepoint in
    /// the table. Calls the real tokenizer (`merge::split_words`).
    #[test]
    fn word_tokenization_lossless(line in common::arb_markdown()) {
        let tokens = split_words(&line);
        prop_assert_eq!(tokens.concat(), line.clone());
        // Whitespace only ever trails a token; a token never starts after one.
        for t in &tokens {
            let body = t.trim_end_matches(|c: char| c.is_whitespace());
            prop_assert!(!body.chars().any(|c| c.is_whitespace()));
        }
    }

    /// §8.3.4 length tie: divergent single-line replacements of equal length
    /// are not a contiguous subset, so 8.3.4 must not apply and LWW (8.3.5)
    /// decides: later `created_at` wins, ties go to the lex-smaller `rev_id`.
    /// The result must not depend on argument order in either mode.
    #[test]
    fn superset_length_tie_falls_through_to_lww(
        a in "[a-z]{1,6}",
        b in "[a-z]{1,6}",
        (lr, rr) in (arb_rev_id(), arb_rev_id()).prop_filter("distinct", |(x, y)| x != y),
        (lt, rt) in (arb_ts(), arb_ts()),
        auto in any::<bool>(),
    ) {
        prop_assume!(a != b);
        let base = "BASE\n"; // outside [a-z], so both sides always change it
        let l = side(&format!("{a}\n"), &lr, &lt);
        let r = side(&format!("{b}\n"), &rr, &rt);
        let out = merge(base, &l, &r, auto);
        prop_assert_eq!(&out, &merge(base, &r, &l, auto));
        let winner = if lt != rt {
            if lt > rt { &l } else { &r }
        } else if lr < rr {
            &l
        } else {
            &r
        };
        prop_assert_eq!(out, winner.content.clone());
    }

    /// §8.3.3 sub-line merge: edits to different words of one line (separated
    /// by any White_Space codepoint) combine,
    /// in either argument order (when auto-resolve is on); with it off, the
    /// result is still commutative and clean.
    #[test]
    fn sub_line_merge_symmetry(
        words in prop::collection::vec("[a-z]{1,6}", 3..8),
        i in any::<prop::sample::Index>(),
        j in any::<prop::sample::Index>(),
        ei in "[A-Z]{1,5}",
        ej in "[A-Z]{1,5}",
        seps in prop::collection::vec(
            prop::sample::select(
                std::iter::once(' ').chain(common::WHITE_SPACE_TABLE.iter().copied()).collect::<Vec<_>>()
            ),
            8,
        ),
    ) {
        let n = words.len();
        let (i, j) = (i.index(n), j.index(n));
        prop_assume!(i.abs_diff(j) >= 2); // adjacent words may touch in the diff
        let mk = |edits: &[(usize, &str)]| {
            let mut w = words.clone();
            for (k, e) in edits { w[*k] = e.to_string(); }
            // Separators come from the §8.3.3 White_Space table (U+0085,
            // U+2028, ...), so the real tokenizer must keep them intact.
            let mut line = String::new();
            for (k, word) in w.iter().enumerate() {
                if k > 0 { line.push(seps[k - 1]); }
                line.push_str(word);
            }
            line.push('\n');
            line
        };
        let base = mk(&[]);
        let l = side(&mk(&[(i, &ei)]), "aaaa", TIMESTAMPS[0]);
        let r = side(&mk(&[(j, &ej)]), "bbbb", TIMESTAMPS[0]);
        let expected = mk(&[(i, &ei), (j, &ej)]);

        prop_assert_eq!(merge(&base, &l, &r, true), expected.clone());
        prop_assert_eq!(merge(&base, &r, &l, true), expected);
        prop_assert_eq!(merge(&base, &l, &r, false), merge(&base, &r, &l, false));
    }

    /// §8.3.3: a word that either side replaced or deleted doesn't come back, the other
    /// base words stay in order, and no inserted word is lost or doubled.
    #[test]
    fn sub_line_merge_keeps_every_word_edit(
        // Per word: whether each side inserts a word before it, and who changes it: left
        // (0 or 1), right (2 or 3) or nobody. Even numbers delete the word, odd ones
        // replace it. No word is changed by both, so that few edits overlap.
        words in prop::collection::vec(
            (prop::bool::weighted(0.25), prop::bool::weighted(0.25), 0u8..10),
            3..8,
        ),
        swap_ids in any::<bool>(),
    ) {
        let build = |edits: Vec<(bool, Option<u8>)>, tag: &str| {
            let mut line = String::new();
            for (i, (insert, change)) in edits.into_iter().enumerate() {
                if insert { line.push_str(&format!("{tag}ins{i} ")); }
                match change {
                    None => line.push_str(&format!("w{i} ")),
                    Some(0) => {}
                    Some(_) => line.push_str(&format!("{tag}new{i} ")),
                }
            }
            line + "end\n"
        };
        let base = build(vec![(false, None); words.len()], "");
        let left = build(
            words.iter().map(|w| (w.0, (w.2 < 2).then_some(w.2 % 2))).collect(),
            "l",
        );
        let right = build(
            words.iter().map(|w| (w.1, (2..4).contains(&w.2).then_some(w.2 % 2))).collect(),
            "r",
        );
        let (lr, rr) = if swap_ids { ("bbbb", "aaaa") } else { ("aaaa", "bbbb") };
        let (out, stats) = three_way_merge_with_auto_resolve(
            &base, &left, &right, lr, rr, TIMESTAMPS[0], TIMESTAMPS[0], true,
        );
        // Not if a side changed nothing, or inserted inside a longer edit of the other.
        prop_assume!(stats.sub_line == 1);

        let is_base_word = |w: &&str| w.starts_with('w');
        let kept: Vec<&str> = base
            .split_whitespace()
            .filter(is_base_word)
            .filter(|w| left.split_whitespace().any(|x| x == *w))
            .filter(|w| right.split_whitespace().any(|x| x == *w))
            .collect();
        let out_base: Vec<&str> = out.split_whitespace().filter(is_base_word).collect();
        prop_assert_eq!(out_base, kept, "{:?} + {:?} = {:?}", left, right, out);

        for (side, tag) in [(&left, "l"), (&right, "r")] {
            let added = |s: &str| -> Vec<String> {
                s.split_whitespace().filter(|w| w.starts_with(tag)).map(str::to_string).collect()
            };
            prop_assert_eq!(added(&out), added(side), "{:?} + {:?} = {:?}", left, right, out);
        }
    }

    /// §8.3.3: if the word edits of both sides are the same or at different places, each is
    /// made once, and the order of the revision IDs doesn't matter.
    #[test]
    fn sub_line_merge_makes_the_same_edit_once(
        // Per place: who edits it, and how. An unchanged word follows each place, so that
        // edits at different places don't touch.
        places in prop::collection::vec(
            (
                prop::sample::select(vec!["", "l", "r", "lr"]),
                prop::sample::select(vec!["insert", "replace", "delete"]),
                1usize..3,
            ),
            1..8,
        ),
        (lt, rt) in (arb_ts(), arb_ts()),
    ) {
        // The line with the edits that `made` selects.
        let build = |made: &dyn Fn(&str) -> bool| {
            let mut line = String::new();
            for (i, (who, how, count)) in places.iter().enumerate() {
                let made = made(who);
                if made && *how != "delete" {
                    for k in 0..*count { line.push_str(&format!("new{i}.{k} ")); }
                }
                if !made || *how == "insert" {
                    for k in 0..*count { line.push_str(&format!("old{i}.{k} ")); }
                }
                line.push_str(&format!("keep{i} "));
            }
            line + "end\n"
        };
        let base = build(&|_| false);
        let left = build(&|who| who.contains('l'));
        let right = build(&|who| who.contains('r'));
        let merged = build(&|who| !who.is_empty());

        for (lr, rr) in [("aaaa", "bbbb"), ("bbbb", "aaaa")] {
            let (out, stats) = three_way_merge_with_auto_resolve(
                &base, &left, &right, lr, rr, &lt, &rt, true,
            );
            prop_assert_eq!(&out, &merged, "{:?} + {:?}", left, right);
            prop_assert_eq!(stats.lww, 0);
        }
    }

    /// §8.3.3: if one side changes only the last word, the merge has all other words as the
    /// other side has them. With few different words, they move and repeat, so this fails if
    /// an edit is applied at the wrong place.
    #[test]
    fn sub_line_merge_applies_word_edits_at_their_place(
        base in prop::collection::vec(prop::sample::select(vec!["a", "b", "c"]), 0..8),
        edited in prop::collection::vec(prop::sample::select(vec!["a", "b", "c"]), 0..8),
        swap_ids in any::<bool>(),
    ) {
        let line = |words: &[&str], last: &str| {
            words.iter().map(|w| format!("{w} ")).collect::<String>() + last + "\n"
        };
        let (lr, rr) = if swap_ids { ("bbbb", "aaaa") } else { ("aaaa", "bbbb") };
        let (out, stats) = three_way_merge_with_auto_resolve(
            &line(&base, "end"), &line(&edited, "end"), &line(&base, "END"),
            lr, rr, TIMESTAMPS[0], TIMESTAMPS[0], true,
        );
        prop_assert_eq!(out, line(&edited, "END"), "{:?} -> {:?}", base, edited);
        prop_assert_eq!(stats.lww, 0);
    }

    /// §10.1 n-way: heads are sorted by rev ID, then folded pairwise, so the
    /// result is independent of the order the heads were discovered. There is
    /// no production n-way function in verso-core, so this validates the §10.1
    /// procedure as written; the sort does the work, so this guards the
    /// procedure's definition, not production code (move it to the real fold
    /// when one lands). (The extra heads `c`/`d` derive from a different
    /// base, which is fine since only head order is under test).
    #[test]
    fn n_way_order_independent(
        (base, a, b) in arb_three_way(),
        (_, c, d) in arb_three_way(),
        seed in any::<u64>(),
        auto in any::<bool>(),
    ) {
        let heads = vec![
            side(&a, "1111", TIMESTAMPS[0]),
            side(&b, "2222", TIMESTAMPS[1]),
            side(&c, "3333", TIMESTAMPS[2]),
            side(&d, "4444", TIMESTAMPS[0]),
        ];
        let fold = |mut hs: Vec<Side>| {
            hs.sort_by(|x, y| x.rev.cmp(&y.rev));
            let mut acc = hs[0].clone();
            for (i, h) in hs.iter().enumerate().skip(1) {
                let content = merge(&base, &acc, h, auto);
                acc = side(&content, &format!("m{i}"), TIMESTAMPS[2]);
            }
            acc.content
        };
        let expected = fold(heads.clone());
        // Deterministic Fisher–Yates shuffle from `seed`.
        let mut shuffled = heads;
        let mut s = seed | 1;
        for k in (1..shuffled.len()).rev() {
            s ^= s << 13; s ^= s >> 7; s ^= s << 17;
            shuffled.swap(k, (s % (k as u64 + 1)) as usize);
        }
        prop_assert_eq!(fold(shuffled), expected);
    }
}
