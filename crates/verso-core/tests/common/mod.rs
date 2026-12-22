//! Shared proptest generators for verso-core property tests.
//!
//! Not every generator is used by every property test file, so allow
//! dead code at the module level rather than per-item.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use verso_core::canon::content_hash;
use verso_core::objects::{compute_contributor_id, Revision};
use verso_core::store::Store;

// ---------------------------------------------------------------------------
// arb_markdown
// ---------------------------------------------------------------------------

/// Every codepoint in the spec §8.3.3 White_Space table.
pub const WHITE_SPACE_TABLE: &[char] = &[
    '\u{0009}', // tab
    '\u{000B}', // vertical tab
    '\u{000C}', // form feed
    '\u{0085}', // NEL
    '\u{00A0}', // NBSP
    '\u{1680}', // ogham space mark
    '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}', '\u{2006}', '\u{2007}',
    '\u{2008}', '\u{2009}', '\u{200A}', '\u{2028}', // line separator
    '\u{2029}', // paragraph separator
    '\u{202F}', // narrow no-break space
    '\u{205F}', // medium mathematical space
    '\u{3000}', // ideographic space
];

const COMBINING_MARKS: &[char] = &[
    '\u{0301}', // combining acute accent
    '\u{0308}', // combining diaeresis
    '\u{0327}', // combining cedilla
    '\u{05B0}', // hebrew point sheva
    '\u{0654}', // arabic hamza above
];

/// Characters outside the Basic Multilingual Plane.
const ASTRAL_CHARS: &[char] = &[
    '\u{1F600}', // emoji
    '\u{10000}', // linear B syllable
    '\u{1F4A9}', // pile of poo
    '\u{20000}', // CJK extension B
    '\u{1D11E}', // musical symbol G clef
];

fn word_fragment() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9]{0,8}"
}

fn white_space_fragment() -> impl Strategy<Value = String> {
    prop::sample::select(WHITE_SPACE_TABLE).prop_map(|c| c.to_string())
}

fn combining_mark_fragment() -> impl Strategy<Value = String> {
    prop::sample::select(COMBINING_MARKS).prop_map(|c| c.to_string())
}

fn astral_fragment() -> impl Strategy<Value = String> {
    prop::sample::select(ASTRAL_CHARS).prop_map(|c| c.to_string())
}

fn line_ending_fragment() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("\n".to_string()),
        Just("\r".to_string()),
        Just("\r\n".to_string()),
    ]
}

/// A run of 3+ blank lines, to stress §3.6 collapsing.
fn blank_run_fragment() -> impl Strategy<Value = String> {
    (3u8..6).prop_map(|n| "\n".repeat(n as usize))
}

/// Trailing whitespace to append after a word (line ending decides EOL).
fn trailing_whitespace_fragment() -> impl Strategy<Value = String> {
    (2u8..5).prop_map(|n| " ".repeat(n as usize))
}

fn markdown_fragment() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => word_fragment(),
        2 => white_space_fragment(),
        2 => combining_mark_fragment(),
        2 => astral_fragment(),
        2 => line_ending_fragment(),
        1 => blank_run_fragment(),
        1 => trailing_whitespace_fragment(),
    ]
}

/// Arbitrary document content, built to stress the canon and merge
/// properties: astral-plane characters, combining marks adjacent to
/// newlines, every §8.3.3 whitespace codepoint, lone `\r`/`\n`, `\r\n`,
/// mixed line endings within one document, runs of 3+ blank lines,
/// trailing whitespace (mid-document and at EOF), and the empty string.
pub fn arb_markdown() -> impl Strategy<Value = String> {
    prop_oneof![
        1 => Just(String::new()),
        9 => prop::collection::vec(markdown_fragment(), 0..40)
            .prop_map(|fragments| fragments.concat()),
    ]
}

// ---------------------------------------------------------------------------
// arb_dag
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct NodeSpec {
    want_parent1: bool,
    raw_parent1: u32,
    want_parent2: bool,
    raw_parent2: u32,
    contributor_idx: u8,
    message_present: bool,
    message_seed: u8,
}

fn node_spec_strategy() -> impl Strategy<Value = NodeSpec> {
    (
        any::<bool>(),
        any::<u32>(),
        any::<bool>(),
        any::<u32>(),
        any::<u8>(),
        any::<bool>(),
        any::<u8>(),
    )
        .prop_map(
            |(
                want_parent1,
                raw_parent1,
                want_parent2,
                raw_parent2,
                contributor_idx,
                message_present,
                message_seed,
            )| NodeSpec {
                want_parent1,
                raw_parent1,
                want_parent2,
                raw_parent2,
                contributor_idx,
                message_present,
                message_seed,
            },
        )
}

/// Build a DAG from node specs. Each node's parents are chosen (by index
/// modulo) from strictly earlier nodes, so the result is acyclic and
/// topologically ordered by construction. Depending on how the random
/// bits land, this covers linear chains, single fork/join, criss-cross,
/// multiple disjoint components (when a later node picks no parents), and
/// single-node graphs (when only one spec is generated).
fn build_dag(specs: Vec<NodeSpec>) -> Vec<Revision> {
    let mut revisions: Vec<Revision> = Vec::with_capacity(specs.len());
    for (i, spec) in specs.into_iter().enumerate() {
        let mut parent_indices: Vec<usize> = Vec::new();
        if i > 0 && spec.want_parent1 {
            parent_indices.push((spec.raw_parent1 as usize) % i);
        }
        if i > 0 && spec.want_parent2 {
            let idx = (spec.raw_parent2 as usize) % i;
            if !parent_indices.contains(&idx) {
                parent_indices.push(idx);
            }
        }

        // Parents must be sorted lexicographically (§7.2).
        let mut parents: Vec<String> = parent_indices
            .into_iter()
            .map(|idx| revisions[idx].rev_id.clone())
            .collect();
        parents.sort();

        let content = format!("node-{}\n", i);
        let hash = content_hash(&content);
        let contributor = compute_contributor_id(&format!(
            "contributor{}@example.com",
            spec.contributor_idx % 5
        ));
        let message = if spec.message_present {
            Some(format!("msg-{}", spec.message_seed))
        } else {
            None
        };
        let rev_id = Revision::compute_id(&parents, &contributor, message.as_deref(), &hash, &[]);

        revisions.push(Revision {
            rev_id,
            parents,
            contributor,
            message,
            content_hash: hash,
            assets: vec![],
            created_at: "2024-01-01T00:00:00Z".to_string(),
            session: None,
        });
    }
    revisions
}

/// Arbitrary revision DAG. Each node has ≤2 parents (§7.4 item 1),
/// parents sorted lexicographically (§7.2), and `rev_id`s computed via
/// `Revision::compute_id` so they're real content-addressed hashes rather
/// than synthetic labels.
pub fn arb_dag() -> impl Strategy<Value = Vec<Revision>> {
    (1usize..=12)
        .prop_flat_map(|n| prop::collection::vec(node_spec_strategy(), n))
        .prop_map(build_dag)
}

// ---------------------------------------------------------------------------
// arb_three_way
// ---------------------------------------------------------------------------

fn base_line_strategy() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9 ]{0,20}"
}

/// Raw edit-op bits: `kind` selects insert/delete/replace/whitespace-only
/// (mod 4), `idx_seed` picks the target line (mod current length), and
/// `text` supplies content for insert/replace.
fn edit_op_strategy() -> impl Strategy<Value = (u8, u32, String)> {
    (any::<u8>(), any::<u32>(), "[a-zA-Z0-9 ]{0,12}")
}

/// Apply a sequence of line-level edits in place: insert, delete, replace,
/// or a whitespace-only change (append a Markdown hard-break).
fn apply_edits(lines: &mut Vec<String>, ops: &[(u8, u32, String)]) {
    for (kind, idx_seed, text) in ops {
        let len = lines.len();
        match kind % 4 {
            0 => {
                let idx = if len == 0 {
                    0
                } else {
                    (*idx_seed as usize) % (len + 1)
                };
                lines.insert(idx, text.clone());
            }
            1 => {
                if len > 0 {
                    lines.remove((*idx_seed as usize) % len);
                }
            }
            2 => {
                if len > 0 {
                    let idx = (*idx_seed as usize) % len;
                    lines[idx] = text.clone();
                }
            }
            _ => {
                if len > 0 {
                    let idx = (*idx_seed as usize) % len;
                    let trimmed = lines[idx].trim_end();
                    lines[idx] = format!("{}  ", trimmed);
                }
            }
        }
    }
}

/// A `(base, left, right)` triple where `left` and `right` are each
/// derived from `base` via a random sequence of line-level edits (insert,
/// delete, replace, whitespace-only change) rather than independently
/// random, so merge properties see plausibly related inputs instead of
/// hunks that conflict almost everywhere.
pub fn arb_three_way() -> impl Strategy<Value = (String, String, String)> {
    (
        prop::collection::vec(base_line_strategy(), 0..10),
        prop::collection::vec(edit_op_strategy(), 0..5),
        prop::collection::vec(edit_op_strategy(), 0..5),
    )
        .prop_map(|(base_lines, left_ops, right_ops)| {
            let mut left_lines = base_lines.clone();
            apply_edits(&mut left_lines, &left_ops);
            let mut right_lines = base_lines.clone();
            apply_edits(&mut right_lines, &right_ops);

            let base = format!("{}\n", base_lines.join("\n"));
            let left = format!("{}\n", left_lines.join("\n"));
            let right = format!("{}\n", right_lines.join("\n"));
            (base, left, right)
        })
}

// ---------------------------------------------------------------------------
// arb_store
// ---------------------------------------------------------------------------

fn tmp_dir() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("verso_proptest_{}_{}", std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("failed to create temp dir for arb_store");
    dir
}

/// A temp-dir-backed `Store` that removes its backing directory on drop, so
/// property tests using `arb_store()` don't leak `.verso.*` directories under
/// the system temp directory across repeated runs.
#[derive(Debug)]
pub struct TempStore {
    store: Store,
}

impl std::ops::Deref for TempStore {
    type Target = Store;

    fn deref(&self) -> &Store {
        &self.store
    }
}

impl Drop for TempStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.store.root);
    }
}

/// A temp-dir-backed `Store` populated from an `arb_dag()`, for the
/// merge-base properties. Cleans up its temp directory when dropped.
pub fn arb_store() -> impl Strategy<Value = TempStore> {
    arb_dag().prop_map(|revisions| {
        let dir = tmp_dir();
        let store = Store::init(&dir, "document").expect("failed to init store for arb_store");
        for rev in &revisions {
            store
                .store_revision(rev)
                .expect("failed to store revision for arb_store");
        }
        TempStore { store }
    })
}
