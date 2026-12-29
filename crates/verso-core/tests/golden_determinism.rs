//! Golden-output guard for the dependencies verso's determinism rests on.
//!
//! Revision IDs (spec §4.1.1) are SHA-256 over canonical bytes, and merge
//! output (spec §8) comes from the `similar` crate's diff. A dependency bump
//! that changed either would silently fork every existing document's history,
//! so this test pins concrete outputs captured before such bumps. If a value
//! here changes, the bump that changed it must not ship.
//!
//! Only a change of the merge rules in the spec may change a value. The last one was the
//! order of word edits at the same place (spec §8.3.3, #129), which changed one merge each
//! in the first and the third corpus.

use verso_core::canon::{canonicalize, content_hash};
use verso_core::merge::three_way_merge_with_auto_resolve;
use verso_core::objects::{AssetEntry, Revision};

/// Small deterministic PRNG (SplitMix64), so the corpus does not depend on `rand`.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const WORDS: &[&str] = &[
    "alpha", "beta", "gamma", "delta", "the", "a", "verso", "merge", "line", "café", "naïve",
    "日本", "-", "*", "#", "", "  ", "end.",
];

/// Corpus shape. `odd_eols` mixes in `\r\n` line endings, lone `\r` inside
/// lines, and documents without a trailing newline. Merge inputs are normally
/// canonicalized to `\n`, but the diff library tokenizes these specially.
struct Corpus {
    seed: u64,
    cases: usize,
    max_lines: u64,
    max_edits: u64,
    odd_eols: bool,
}

fn random_line(rng: &mut SplitMix64, odd_eols: bool) -> String {
    let n = rng.below(6);
    let mut line = (0..n)
        .map(|_| WORDS[rng.below(WORDS.len() as u64) as usize])
        .collect::<Vec<_>>()
        .join(" ");
    if odd_eols {
        match rng.below(4) {
            0 => line.push('\r'),
            1 => line.push_str(" x\ry"),
            _ => {}
        }
    }
    line
}

fn random_doc(rng: &mut SplitMix64, c: &Corpus) -> Vec<String> {
    (0..rng.below(c.max_lines))
        .map(|_| random_line(rng, c.odd_eols))
        .collect()
}

/// Apply a few random line edits (replace, insert, delete, word tweak).
fn mutate(rng: &mut SplitMix64, base: &[String], c: &Corpus) -> Vec<String> {
    let mut lines = base.to_vec();
    for _ in 0..rng.below(c.max_edits) {
        let pos = if lines.is_empty() {
            0
        } else {
            rng.below(lines.len() as u64) as usize
        };
        match rng.below(4) {
            0 if !lines.is_empty() => lines[pos] = random_line(rng, c.odd_eols),
            1 => lines.insert(pos, random_line(rng, c.odd_eols)),
            2 if !lines.is_empty() => {
                lines.remove(pos);
            }
            3 if !lines.is_empty() => {
                let extra = WORDS[rng.below(WORDS.len() as u64) as usize];
                lines[pos] = format!("{} {}", lines[pos], extra);
            }
            _ => lines.push(random_line(rng, c.odd_eols)),
        }
    }
    lines
}

fn join(lines: &[String], trailing_newline: bool) -> String {
    let mut s = lines.join("\n");
    if !s.is_empty() && trailing_newline {
        s.push('\n');
    }
    s
}

#[test]
fn sha256_known_vectors() {
    // FIPS 180-2 test vectors, via the same code path as content hashing.
    assert_eq!(
        content_hash(""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        content_hash("abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn revision_ids_are_stable() {
    let content = canonicalize("# Title\r\n\r\nHello, café.  \n\n\n");
    let hash = content_hash(&content);
    assert_eq!(
        hash,
        "1c7e31e4a867275f86762c8caf5dbabd253cc992777afa29af682ba9a50506c0"
    );

    let root = Revision::compute_id(&[], "ff8d9819fc0e12bf", Some("initial"), &hash, &[]);
    assert_eq!(
        root,
        "cbe31eba053becc8c1fc8903632d216acc3a86acda7e8390b468da0dec8acbbf"
    );

    let assets = vec![
        AssetEntry {
            path: "z.png".into(),
            hash: content_hash("z"),
            size: 1,
        },
        AssetEntry {
            path: "a.png".into(),
            hash: content_hash("a"),
            size: 1,
        },
    ];
    let merge = Revision::compute_id(
        &[root.clone(), "0000000000000000".into()],
        "verso-merge <>",
        Some("auto-merge\nline two \\ backslash"),
        &hash,
        &assets,
    );
    assert_eq!(
        merge,
        "f10bb8fe4052f50e3eadfceb8645bc77441f5c311be4f258f3b6532e9f32af20"
    );
}

#[test]
fn merge_output_is_stable() {
    // Explicit cases, readable on failure.
    let (out, stats) = three_way_merge_with_auto_resolve(
        "a\nb\nc\n",
        "a\nB\nc\n",
        "a\nb\nC\n",
        "aaaa",
        "bbbb",
        "",
        "",
        true,
    );
    assert_eq!(out, "a\nB\nC\n");
    assert_eq!(stats.total(), 0);

    let (out, stats) = three_way_merge_with_auto_resolve(
        "the quick brown fox\n",
        "the slow brown fox\n",
        "the quick brown dog\n",
        "aaaa",
        "bbbb",
        "2026-01-01T00:00:00Z",
        "2026-01-02T00:00:00Z",
        true,
    );
    assert_eq!(out, "the slow brown dog\n");
    assert_eq!((stats.sub_line, stats.total()), (1, 1));

    // Randomized corpora: every output and its stats, folded into one digest.
    // Small documents exercise the merge logic; large ones (over 100 lines)
    // reach the diff library's separate code path for long inputs.
    // On mismatch, rerun with GOLDEN_DUMP=<prefix> to write each transcript
    // to <prefix>-<seed>.txt, and diff it against one from the old build.
    let corpora = [
        (
            Corpus {
                seed: 0x5EED_0613,
                cases: 3000,
                max_lines: 12,
                max_edits: 4,
                odd_eols: false,
            },
            "c8e8fcc9d5cea7cd208629f16a26d3f42abc1836c085dd69723795ee28539b29",
        ),
        (
            Corpus {
                seed: 0x5EED_0614,
                cases: 300,
                max_lines: 400,
                max_edits: 40,
                odd_eols: false,
            },
            "33465d61d792d28e04ca18a5b80d6a8b520290738371caf6d1194eb666273c8a",
        ),
        (
            Corpus {
                seed: 0x5EED_0615,
                cases: 2000,
                max_lines: 12,
                max_edits: 4,
                odd_eols: true,
            },
            "311d8b70ca67b60b5847a2a1b96e5bce641286ecb85ec2ce01744b4b5ffb7de5",
        ),
    ];
    let mismatches: Vec<String> = corpora
        .iter()
        .filter_map(|(c, expected)| {
            let got = corpus_digest(c);
            (got != *expected).then(|| format!("seed {:#x}: got {got}", c.seed))
        })
        .collect();
    assert!(
        mismatches.is_empty(),
        "merge output changed: {mismatches:?}"
    );
}

fn corpus_digest(c: &Corpus) -> String {
    let mut rng = SplitMix64(c.seed);
    let mut transcript = String::new();
    for i in 0..c.cases {
        let base = random_doc(&mut rng, c);
        let left = mutate(&mut rng, &base, c);
        let right = mutate(&mut rng, &base, c);
        let auto = rng.below(2) == 0;
        let later_ts = if rng.below(2) == 0 {
            "2026-01-02T00:00:00Z"
        } else {
            "2025-12-31T00:00:00Z"
        };
        // Only the odd-EOL corpus drops trailing newlines; the others keep
        // the RNG sequence they were captured with.
        let mut trailing = || !c.odd_eols || rng.below(4) != 0;
        let (base, left, right) = (
            join(&base, trailing()),
            join(&left, trailing()),
            join(&right, trailing()),
        );
        let (out, stats) = three_way_merge_with_auto_resolve(
            &base,
            &left,
            &right,
            "1111",
            "2222",
            "2026-01-01T00:00:00Z",
            later_ts,
            auto,
        );
        transcript.push_str(&format!(
            "#{i}\nbase {base:?}\nleft {left:?}\nright {right:?}\nout {out:?}\nstats {} {} {} {} {} {}\n",
            stats.keep_both,
            stats.sub_line,
            stats.whitespace,
            stats.superset,
            stats.lww,
            stats.lww_loser.as_deref().unwrap_or("-"),
        ));
    }
    if let Ok(prefix) = std::env::var("GOLDEN_DUMP") {
        std::fs::write(format!("{prefix}-{:#x}.txt", c.seed), &transcript).unwrap();
    }
    content_hash(&transcript)
}
