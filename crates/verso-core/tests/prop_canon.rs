//! Property tests for canonicalization (spec §3).
//!
//! The integrity story (§F.8) relies on `canonicalize` being a fixed-point
//! function: otherwise the same logical document could hash differently
//! depending on how many times it round-tripped through a commit.

mod common;

use common::arb_markdown;
use proptest::prelude::*;
use unicode_normalization::{is_nfc, UnicodeNormalization};
use verso_core::canon::{canonicalize, content_hash};

/// §8.3.3 White_Space table (the set §3.3 step 2 strips).
const WHITE_SPACE: &[char] = &[
    '\u{0009}', '\u{000A}', '\u{000B}', '\u{000C}', '\u{000D}', '\u{0020}', '\u{0085}', '\u{00A0}',
    '\u{1680}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}', '\u{2006}',
    '\u{2007}', '\u{2008}', '\u{2009}', '\u{200A}', '\u{2028}', '\u{2029}', '\u{202F}', '\u{205F}',
    '\u{3000}',
];

/// Fragments targeting the §3.6 × §3.7 interaction and §3.2 / U+2028-9.
fn interaction_fragment() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => prop::sample::select(vec![
            "e", "a", "o", "u", "A", "\u{0065}\u{0301}", "\u{00E9}", "\u{1E9B}\u{0323}",
            "\u{0041}\u{030A}", "\u{212B}", "\u{2126}", "\u{0344}", "\u{0F73}", "\u{AC00}",
            "\u{1100}\u{1161}", "\u{1161}",
        ]).prop_map(String::from),
        2 => prop::sample::select(vec![
            "\u{0301}", "\u{0308}", "\u{0323}", "\u{030A}", "\u{0327}", "\u{0654}", "\u{05B0}",
            "\u{0340}", "\u{0341}", "\u{0343}", "\u{1161}", "\u{11A8}",
        ]).prop_map(String::from),
        3 => prop::sample::select(vec![
            " ", "  ", "   ", "\t", "\u{00A0}", "\u{0085}", "\u{2000}", "\u{2001}", "\u{2007}", "\u{202F}", "\u{1680}", "\u{205F}", "\u{2028}",
            "\u{2029}", "\u{3000}", "\u{000B}", "\u{000C}", "\u{FEFF}",
        ]).prop_map(String::from),
        4 => prop::sample::select(vec!["\n", "\n\n", "\n\n\n", "\n\n\n\n", "\r", "\r\n", "\r\n\r\n"])
            .prop_map(String::from),
    ]
}

fn arb_interaction() -> impl Strategy<Value = String> {
    prop::collection::vec(interaction_fragment(), 0..30).prop_map(|v| v.concat())
}

fn arb_input() -> impl Strategy<Value = String> {
    prop_oneof![arb_markdown(), arb_interaction(), any::<String>()]
}

/// Already-canonical inputs: the distribution real commits hit.
fn arb_canonical() -> impl Strategy<Value = String> {
    prop_oneof![arb_markdown(), arb_interaction()].prop_map(|s| canonicalize(&s))
}

/// Assert the §3.1–§3.8 postconditions on a canonical string.
fn check_postconditions(c: &str) -> Result<(), TestCaseError> {
    // §3.1: no BOM at start.
    prop_assert!(!c.starts_with('\u{FEFF}'), "BOM present: {:?}", c);
    // §3.2: no CR.
    prop_assert!(!c.contains('\r'), "CR present: {:?}", c);
    // §3.4: ends with a LF.
    prop_assert!(c.ends_with('\n'), "no trailing LF: {:?}", c);
    // §3.4: exactly one trailing LF; an all-LF document collapses to one LF
    // (§3.6 "All-blank documents").
    if c.trim_end_matches('\n').is_empty() {
        prop_assert_eq!(c, "\n");
    } else {
        prop_assert!(!c.ends_with("\n\n"), "extra trailing LF: {:?}", c);
    }
    // §3.6: no run of 3+ blank lines (4+ LFs).
    prop_assert!(!c.contains("\n\n\n\n"), "4+ LF run: {:?}", c);
    // §3.7: NFC.
    prop_assert!(is_nfc(c), "not NFC: {:?}", c);
    prop_assert_eq!(c.nfc().collect::<String>(), c);
    // §3.3: trailing whitespace is either nothing or exactly two spaces
    // preceded by a non-whitespace char.
    for line in c.strip_suffix('\n').unwrap_or(c).split('\n') {
        let stripped = line.trim_end_matches(' ');
        let trailing = line.len() - stripped.len();
        prop_assert!(
            trailing == 0 || trailing == 2,
            "bad trailing spaces: {:?}",
            line
        );
        if let Some(last) = stripped.chars().last() {
            prop_assert!(
                !WHITE_SPACE.contains(&last),
                "trailing whitespace {:?} in {:?}",
                last,
                line
            );
        }
        // §3.3 step 1 applies to a line of 2+ spaces too, so a spaces-only
        // line is kept as exactly two spaces (the check above); it is not a
        // §3.6 blank line.
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// §F.8: canonicalize is idempotent.
    #[test]
    fn idempotent(s in arb_input()) {
        let once = canonicalize(&s);
        prop_assert_eq!(canonicalize(&once), once);
    }

    /// §F.8: every canonical output is a fixed point (canonical-seeded input).
    #[test]
    fn canonical_outputs_are_fixed_points(c in arb_canonical()) {
        prop_assert_eq!(canonicalize(&c), c);
    }

    /// §F.8: content hash is stable across repeated canonicalization.
    #[test]
    fn hash_stable(s in arb_input()) {
        let once = canonicalize(&s);
        let twice = canonicalize(&once);
        prop_assert_eq!(content_hash(&once), content_hash(&twice));
    }

    /// §3.3 / §3.6 × §3.7: step interaction with combining marks, NFC-composed
    /// whitespace/lines, and U+2028/U+2029.
    #[test]
    fn step_interaction(s in arb_interaction()) {
        let once = canonicalize(&s);
        prop_assert_eq!(canonicalize(&once), once.clone());
        check_postconditions(&once)?;
    }

    /// §3.1–§3.8 postconditions on arbitrary input.
    #[test]
    fn postconditions(s in arb_input()) {
        let c = canonicalize(&s);
        check_postconditions(&c)?;
    }

    /// §3.5: non-trailing tabs are preserved.
    #[test]
    fn tabs_preserved(a in "[a-z]{1,5}", b in "[a-z]{1,5}", n in 1usize..4) {
        let tabs = "\t".repeat(n);
        let input = format!("{tabs}{a}{tabs}{b}\n");
        prop_assert_eq!(canonicalize(&input), input);
    }

    /// §3.8: HTML entities are preserved verbatim.
    #[test]
    fn entities_preserved(
        e in prop::sample::select(vec!["&amp;", "&lt;", "&#65;", "&#x1F600;", "&nbsp;", "&eacute;", "&#xE9;"]),
        a in "[a-z]{0,5}",
    ) {
        let input = format!("{a}{e}{a}\n");
        prop_assert_eq!(canonicalize(&input), input);
    }

    /// §3.2: U+2028 / U+2029 are not line terminators; they are
    /// White_Space (§3.3), stripped only when trailing, and kept mid-line.
    #[test]
    fn line_separators_not_line_endings(
        a in "[a-z]{1,5}", b in "[a-z]{1,5}",
        sep in prop::sample::select(vec!['\u{2028}', '\u{2029}']),
    ) {
        prop_assert_eq!(canonicalize(&format!("{a}{sep}{b}\n")), format!("{a}{sep}{b}\n"));
        prop_assert_eq!(canonicalize(&format!("{a}{sep}\n{b}\n")), format!("{a}\n{b}\n"));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(500))]

    /// §3.1: every leading BOM is stripped, regardless of what follows.
    #[test]
    fn leading_boms_stripped(n in 1usize..4, s in arb_input()) {
        let with_bom = format!("{}{}", "\u{FEFF}".repeat(n), s);
        let c = canonicalize(&with_bom);
        prop_assert!(!c.starts_with('\u{FEFF}'), "leading BOM in {:?}", c);
        prop_assert_eq!(&c, &canonicalize(&s));
        prop_assert_eq!(canonicalize(&c), c);
    }

    /// §3.6: runs of 1–2 blank lines are unchanged; 3+ collapse to exactly 2.
    #[test]
    fn blank_line_collapse_exact(a in "[a-z]{1,5}", b in "[a-z]{1,5}", k in 0usize..8) {
        let input = format!("{a}{}{b}\n", "\n".repeat(k + 1));
        let lfs = (k + 1).min(3);
        prop_assert_eq!(canonicalize(&input), format!("{a}{}{b}\n", "\n".repeat(lfs)));
    }

    /// §3.3: trailing run handling with hard breaks and EOF blank lines.
    #[test]
    fn hard_break_and_eof(a in "[a-z]{1,5}", sp in 2usize..6, k in 0usize..5) {
        let input = format!("{a}{}{}", " ".repeat(sp), "\n".repeat(k + 1));
        prop_assert_eq!(canonicalize(&input), format!("{a}  \n"));
    }
}

#[test]
fn degenerate_inputs() {
    // §3.4 / §3.6: empty and all-blank documents become a single LF.
    assert_eq!(canonicalize(""), "\n");
    assert_eq!(canonicalize("\n\n\n\n\n"), "\n");
    // §3.3 worked example.
    assert_eq!(canonicalize("x  \t\n"), "x\n");
    assert_eq!(canonicalize("x\t  \n"), "x  \n");
}
