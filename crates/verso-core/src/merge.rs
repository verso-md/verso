//! Three-way merge algorithm for verso documents.
//!
//! Implements the diff3 merge algorithm per verso spec Sections 8-12,
//! using Myers diff via the `similar` crate.

use chrono::{DateTime, Utc};
use similar::{DiffableStr, TextDiff};
use std::collections::{HashMap, HashSet};

use crate::assets::{references, without_dot_segments};

/// Statistics about auto-resolution applied during merge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutoResolveStats {
    pub keep_both: usize,
    pub sub_line: usize,
    pub whitespace: usize,
    pub superset: usize,
    pub lww: usize,
    /// Revision ID whose text was discarded by Last-Writer-Wins (Section 8.3.5),
    /// or `None` if no LWW resolution occurred.
    ///
    /// Section 8.3.5 point 5 guarantees the losing text stays recoverable from
    /// the revision history, so callers should surface this to the user rather
    /// than reporting only a count. There is at most one losing side per merge:
    /// LWW compares the two revisions' timestamps, not individual hunks, so
    /// every LWW hunk in a single merge resolves the same way.
    pub lww_loser: Option<String>,
    /// The merge was over the edit distance cap (Section 8.2.1): the winner
    /// supplied the whole document, and none of the loser's edits were
    /// applied, overlapping or not. `lww` is 1.
    pub whole_document: bool,
}

impl AutoResolveStats {
    pub fn total(&self) -> usize {
        self.keep_both + self.sub_line + self.whitespace + self.superset + self.lww
    }
}

/// Which auto-resolution strategy was applied.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AutoResolution<'a> {
    /// Both sides inserted at the same point; keep both, ordered by revision ID.
    KeepBoth(Vec<&'a str>),
    /// Sub-line merge: edits within a line don't overlap at word level.
    SubLine(Vec<String>),
    /// Whitespace-only conflict: prefer the content change.
    Whitespace(Vec<&'a str>),
    /// One side's edit is a strict superset of the other's.
    Superset(Vec<&'a str>),
}

impl AutoResolution<'_> {
    fn update_stats(&self, stats: &mut AutoResolveStats) {
        match self {
            Self::KeepBoth(_) => stats.keep_both += 1,
            Self::SubLine(_) => stats.sub_line += 1,
            Self::Whitespace(_) => stats.whitespace += 1,
            Self::Superset(_) => stats.superset += 1,
        }
    }

    fn write_to(&self, output: &mut String) {
        match self {
            Self::KeepBoth(lines) | Self::Whitespace(lines) | Self::Superset(lines) => {
                for line in lines {
                    output.push_str(line);
                }
            }
            Self::SubLine(lines) => {
                for line in lines {
                    output.push_str(line);
                }
            }
        }
    }
}

/// A chunk from diffing base against one side.
#[derive(Debug, Clone)]
#[allow(dead_code)]
enum DiffChunk<'a> {
    /// Lines `base_start..base_end` are unchanged; content is from base.
    Equal {
        base_start: usize,
        base_end: usize,
        lines: Vec<&'a str>,
    },
    /// Lines `base_start..base_end` in base were replaced by `lines`.
    Changed {
        base_start: usize,
        base_end: usize,
        lines: Vec<&'a str>,
    },
}

/// Represents what one side did to a range of base lines.
#[derive(Debug, Clone)]
struct SideEdit<'a> {
    base_start: usize,
    base_end: usize,
    replacement: Vec<&'a str>,
}

/// A classification of what happened to a base region on each side.
#[derive(Debug)]
enum MergeChunk<'a> {
    /// Both sides left this region unchanged.
    Stable(Vec<&'a str>),
    /// Only the left side changed this region.
    LeftOnly(Vec<&'a str>),
    /// Only the right side changed this region.
    RightOnly(Vec<&'a str>),
    /// Both sides changed identically.
    BothSame(Vec<&'a str>),
    /// Both sides changed differently -> conflict.
    Conflict {
        left_lines: Vec<&'a str>,
        right_lines: Vec<&'a str>,
        base_lines: Vec<&'a str>,
    },
}

/// Build a list of diff chunks representing how `modified` differs from `base`.
///
/// The line diff is Myers (`similar`), as spec §8.1 requires. It runs in
/// O((N+M)·D) where D is the edit distance, so it goes quadratic when a side
/// rewrites most of a long document. Callers bound that by checking
/// [`line_diff_exceeds_cap`] first (spec §8.2.1). Swapping the algorithm would
/// break §8.1 and also change merge `rev_id`s; a timing deadline would make
/// output nondeterministic.
fn diff_to_chunks<'a>(base: &'a str, modified: &'a str) -> Vec<DiffChunk<'a>> {
    let diff = TextDiff::from_lines(base, modified);
    let mut chunks = Vec::new();
    let mut base_idx: usize = 0;

    for op in diff.ops() {
        {
            match op.tag() {
                similar::DiffTag::Equal => {
                    let lines: Vec<&str> = diff.iter_changes(op).map(|c| c.value()).collect();
                    let base_start = op.old_range().start;
                    let base_end = op.old_range().end;
                    chunks.push(DiffChunk::Equal {
                        base_start,
                        base_end,
                        lines,
                    });
                    base_idx = base_end;
                }
                similar::DiffTag::Delete => {
                    let base_start = op.old_range().start;
                    let base_end = op.old_range().end;
                    chunks.push(DiffChunk::Changed {
                        base_start,
                        base_end,
                        lines: Vec::new(),
                    });
                    base_idx = base_end;
                }
                similar::DiffTag::Insert => {
                    let lines: Vec<&str> = diff
                        .iter_changes(op)
                        .filter(|c| c.tag() == similar::ChangeTag::Insert)
                        .map(|c| c.value())
                        .collect();
                    chunks.push(DiffChunk::Changed {
                        base_start: base_idx,
                        base_end: base_idx,
                        lines,
                    });
                }
                similar::DiffTag::Replace => {
                    let base_start = op.old_range().start;
                    let base_end = op.old_range().end;
                    let lines: Vec<&str> = diff
                        .iter_changes(op)
                        .filter(|c| c.tag() == similar::ChangeTag::Insert)
                        .map(|c| c.value())
                        .collect();
                    chunks.push(DiffChunk::Changed {
                        base_start,
                        base_end,
                        lines,
                    });
                    base_idx = base_end;
                }
            }
        }
    }

    chunks
}

/// Largest line edit distance (inserted plus deleted lines) from the base to
/// one side that a merge diffs. Past it, the merge is whole-document
/// Last-Writer-Wins. Fixed by spec §8.2.1: replicas that disagree on it produce
/// different merge `rev_id`s, so it must not become configurable.
pub const MAX_LINE_EDIT_DISTANCE: usize = 2_000;

/// True when the line diff from `base` to `modified` is over
/// [`MAX_LINE_EDIT_DISTANCE`] (spec §8.2.1).
fn line_diff_exceeds_cap(base: &str, modified: &str) -> bool {
    // Tokenize exactly as `TextDiff::from_lines` does, so the cap bounds the
    // cost of the diff that follows. `similar` also splits on a lone CR, which
    // canonical content never has (§3.2), so for conformant input these are
    // the LF-delimited lines the spec counts.
    let base_lines = base.tokenize_lines();
    let modified_lines = modified.tokenize_lines();

    // Compare lines as integers: the search below can revisit a line thousands
    // of times.
    let mut ids = HashMap::new();
    let mut lines: Vec<usize> = Vec::with_capacity(base_lines.len() + modified_lines.len());
    for line in base_lines.iter().chain(&modified_lines) {
        let next_id = ids.len();
        lines.push(*ids.entry(*line).or_insert(next_id));
    }
    let (base_ids, modified_ids) = lines.split_at(base_lines.len());
    edit_distance_exceeds(base_ids, modified_ids, MAX_LINE_EDIT_DISTANCE)
}

/// True when the minimal number of insertions plus deletions turning `a` into
/// `b` is greater than `max`.
///
/// The greedy forward search from Myers' paper, stopped after `max` steps:
/// O((N+M)·`max`) time, O(`max`) space beyond the inputs. The answer depends
/// only on the exact edit distance, not on which minimal script a diff picks.
pub(crate) fn edit_distance_exceeds<T: PartialEq>(a: &[T], b: &[T], max: usize) -> bool {
    // Trimming a common prefix and suffix doesn't change the distance.
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[prefix..], &b[prefix..]);
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (a, b) = (&a[..a.len() - suffix], &b[..b.len() - suffix]);

    let (n, m) = (a.len(), b.len());
    if n + m <= max {
        return false;
    }
    if n.abs_diff(m) > max {
        return true;
    }

    // `furthest[k + offset]` is the largest `x` reached on diagonal
    // `k = x - y` so far. Diagonals run -max..=max, plus one either side.
    let offset = max as isize + 1;
    let at = |k: isize| (k + offset) as usize;
    let mut furthest = vec![0usize; 2 * max + 3];
    for d in 0..=max as isize {
        for k in (-d..=d).step_by(2) {
            let (below, above) = (furthest[at(k - 1)], furthest[at(k + 1)]);
            let mut x = if k == -d || (k != d && below < above) {
                above
            } else {
                below + 1
            };
            let mut y = (x as isize - k) as usize;
            while x < n && y < m && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            if x >= n && y >= m {
                return false;
            }
            furthest[at(k)] = x;
        }
    }
    true
}

/// Extract edits (changed regions) from diff chunks.
fn extract_edits<'a>(chunks: &[DiffChunk<'a>]) -> Vec<SideEdit<'a>> {
    let mut edits = Vec::new();
    for chunk in chunks {
        if let DiffChunk::Changed {
            base_start,
            base_end,
            lines,
        } = chunk
        {
            edits.push(SideEdit {
                base_start: *base_start,
                base_end: *base_end,
                replacement: lines.clone(),
            });
        }
    }
    edits
}

/// Attempt to auto-resolve a conflict between left and right lines.
///
/// Tries strategies in order of confidence:
/// 1. Keep both (pure insertions at same point)
/// 2. Whitespace-only conflicts (prefer content change)
/// 3. Sub-line merge (word-level non-overlapping edits)
/// 4. Superset edits (one side's lines are a contiguous subset of the other's)
fn try_auto_resolve<'a>(
    left_lines: &[&'a str],
    right_lines: &[&'a str],
    base_lines_for_region: &[&'a str],
) -> Option<AutoResolution<'a>> {
    // Strategy 1: Keep both for pure insertions.
    // Both sides insert at the same base point. A base region made only of
    // blank lines also counts, provided both sides put real content there
    // (spec §8.3.1 case 2): the canonical form of an empty document is "\n"
    // (§3.4), so two authors writing into fresh documents from the same root
    // would otherwise both "modify" that one blank line and fall through to
    // LWW, dropping one side entirely. Case 2 steps aside for a side
    // that only turned the blank lines into whitespace (§8.3.2) and for one
    // side's text being a contiguous block of the other's (§8.3.4), where
    // keeping both would duplicate the shared lines.
    // Left is already the lex-smaller revision (normalized in three_way_merge),
    // so always put left first for deterministic ordering.
    let insertion_point = base_lines_for_region.is_empty()
        || (is_blank_region(base_lines_for_region)
            && has_content(left_lines)
            && has_content(right_lines)
            && !is_contiguous_subset(left_lines, right_lines)
            && !is_contiguous_subset(right_lines, left_lines));
    if insertion_point && !left_lines.is_empty() && !right_lines.is_empty() {
        let mut combined = Vec::new();
        combined.extend_from_slice(left_lines);
        combined.extend_from_slice(right_lines);
        return Some(AutoResolution::KeepBoth(combined));
    }

    // Strategy 2: Whitespace-only conflicts.
    // One side only changes whitespace, the other changes content.
    if let Some(resolution) = try_whitespace_resolve(left_lines, right_lines, base_lines_for_region)
    {
        return Some(resolution);
    }

    // Strategy 3: Sub-line merge.
    // Both sides edit the same line(s) but in different regions at word level.
    if let Some(resolution) = try_sub_line_merge(left_lines, right_lines, base_lines_for_region) {
        return Some(resolution);
    }

    // Strategy 4: Superset edits.
    // One side's lines are a contiguous subset of the other's.
    if let Some(resolution) = try_superset_resolve(left_lines, right_lines) {
        return Some(resolution);
    }

    None
}

/// True when every line in `lines` is a blank line (exactly `"\n"`, per the
/// adjacent-LF definition in spec §3.6). An empty slice is trivially blank.
fn is_blank_region(lines: &[&str]) -> bool {
    lines.iter().all(|line| *line == "\n")
}

/// True when some line has a non-whitespace character. Whitespace is the
/// §8.3.3 table, which matches Rust's `char::is_whitespace`.
fn has_content(lines: &[&str]) -> bool {
    lines
        .iter()
        .any(|line| line.chars().any(|c| !c.is_whitespace()))
}

/// Check if the difference between two strings is whitespace-only.
fn is_whitespace_only_change(a: &str, b: &str) -> bool {
    a.split_whitespace().eq(b.split_whitespace())
}

/// Strategy 2: Whitespace-only conflicts (prefer content change).
fn try_whitespace_resolve<'a>(
    left_lines: &[&'a str],
    right_lines: &[&'a str],
    base_lines: &[&'a str],
) -> Option<AutoResolution<'a>> {
    if base_lines.is_empty() {
        return None;
    }
    // At least one side must have the same number of lines as base to compare per-line.
    if left_lines.len() != base_lines.len() && right_lines.len() != base_lines.len() {
        return None;
    }

    let left_ws_only = left_lines.len() == base_lines.len()
        && left_lines
            .iter()
            .zip(base_lines.iter())
            .all(|(l, b)| is_whitespace_only_change(l, b));
    let right_ws_only = right_lines.len() == base_lines.len()
        && right_lines
            .iter()
            .zip(base_lines.iter())
            .all(|(r, b)| is_whitespace_only_change(r, b));

    if left_ws_only && !right_ws_only {
        // Left only changed whitespace, right changed content. Prefer right.
        return Some(AutoResolution::Whitespace(right_lines.to_vec()));
    }
    if right_ws_only && !left_ws_only {
        // Right only changed whitespace, left changed content. Prefer left.
        return Some(AutoResolution::Whitespace(left_lines.to_vec()));
    }

    None
}

/// Strategy 3: Sub-line merge using word-level diff.
fn try_sub_line_merge<'a>(
    left_lines: &[&'a str],
    right_lines: &[&'a str],
    base_lines: &[&'a str],
) -> Option<AutoResolution<'a>> {
    // Only works when both sides have the same number of lines as base.
    if left_lines.len() != base_lines.len() || right_lines.len() != base_lines.len() {
        return None;
    }
    if base_lines.is_empty() {
        return None;
    }

    let mut merged_lines = Vec::new();
    for i in 0..base_lines.len() {
        let base_line = base_lines[i];
        let left_line = left_lines[i];
        let right_line = right_lines[i];

        if left_line == right_line {
            // Both sides changed this line the same way.
            merged_lines.push(left_line.to_string());
            continue;
        }

        let left_changed = left_line != base_line;
        let right_changed = right_line != base_line;

        if !left_changed {
            merged_lines.push(right_line.to_string());
            continue;
        }
        if !right_changed {
            merged_lines.push(left_line.to_string());
            continue;
        }

        // Both sides changed this line differently — try word-level merge.
        merged_lines.push(try_word_level_merge(base_line, left_line, right_line)?);
    }

    Some(AutoResolution::SubLine(merged_lines))
}

/// Word tokenization for sub-line merge (spec §8.3.3): split-inclusive on
/// `White_Space`, with whitespace attached to the preceding token.
///
/// Public only so property tests can exercise the real tokenizer.
#[doc(hidden)]
pub fn split_words(line: &str) -> Vec<&str> {
    line.split_inclusive(|c: char| c.is_whitespace()).collect()
}

/// Attempt word-level three-way merge of a single line.
///
/// `left` must be the side with the lex-smaller revision ID (normalized in
/// three_way_merge): its words go first if both sides insert at the same place.
fn try_word_level_merge(base: &str, left: &str, right: &str) -> Option<String> {
    let base_words: Vec<&str> = split_words(base);
    let left_words: Vec<&str> = split_words(left);
    let right_words: Vec<&str> = split_words(right);

    let left_diff = similar::TextDiff::from_slices(&base_words, &left_words);
    let right_diff = similar::TextDiff::from_slices(&base_words, &right_words);

    // Extract edits (range + replacement) in one pass per side.
    let left_edits = extract_word_edits(&left_diff);
    let mut right_edits = extract_word_edits(&right_diff);

    // Check if any ranges overlap — if so, we can't sub-line merge. An edit that both
    // sides made is no overlap (spec §8.3.3).
    for le in &left_edits {
        for re in &right_edits {
            if le.0 < re.1 && re.0 < le.1 && le != re {
                return None; // Overlap
            }
        }
    }

    // An edit that both sides made is made once. Only after the check above, because this
    // compares each edit with all of the other side.
    right_edits.retain(|edit| !left_edits.contains(edit));

    // No overlap — apply both sets of changes.
    let mut all_edits = left_edits;
    all_edits.extend(right_edits);
    // At the same place, an insertion goes before the edit that replaces or deletes the
    // next word (spec §8.3.3). In the other order, `pos` would move back below, and the old
    // word would be written again. The sort is stable, so of two insertions, left's is first.
    all_edits.sort_by_key(|e| (e.0, e.1));

    let mut merged = String::new();
    let mut pos = 0;
    for (start, end, replacement) in &all_edits {
        while pos < *start {
            merged.push_str(base_words[pos]);
            pos += 1;
        }
        for w in replacement {
            merged.push_str(w);
        }
        pos = *end;
    }
    while pos < base_words.len() {
        merged.push_str(base_words[pos]);
        pos += 1;
    }

    // Safety: merged line must preserve the newline terminator if base had one.
    if base.ends_with('\n') && !merged.ends_with('\n') {
        return None;
    }

    Some(merged)
}

/// Extract word-level edits as `(start, end, replacement)` tuples from a diff.
///
/// The positions are counted here, because `similar` can give an insertion that follows a
/// deletion the position it had before the diff was compacted.
fn extract_word_edits<'a>(
    diff: &similar::TextDiff<'_, '_, 'a, str>,
) -> Vec<(usize, usize, Vec<&'a str>)> {
    let mut edits = Vec::new();
    let mut start = 0;
    for op in diff.ops() {
        let end = start + op.old_range().len();
        if op.tag() != similar::DiffTag::Equal {
            let replacement: Vec<&str> = diff
                .iter_changes(op)
                .filter(|c| c.tag() == similar::ChangeTag::Insert)
                .map(|c| c.value())
                .collect();
            edits.push((start, end, replacement));
        }
        start = end;
    }
    edits
}

/// Strategy 4: Check if one side's lines are a contiguous subset of the other's.
///
/// Only matches when the shorter side's lines appear as a contiguous block
/// within the longer side (prefix, suffix, or interior). This avoids false
/// positives where a subsequence match would silently revert deletions.
fn try_superset_resolve<'a>(
    left_lines: &[&'a str],
    right_lines: &[&'a str],
) -> Option<AutoResolution<'a>> {
    if left_lines == right_lines {
        return None; // identical edits are handled elsewhere as BothSame
    }
    // Don't auto-resolve when one side is empty (a deletion) — that would
    // silently revert the deletion by keeping the other side's content.
    if left_lines.is_empty() || right_lines.is_empty() {
        return None;
    }

    if is_contiguous_subset(left_lines, right_lines) {
        // Left is contiguously contained in right — right is the superset.
        return Some(AutoResolution::Superset(right_lines.to_vec()));
    }
    if is_contiguous_subset(right_lines, left_lines) {
        // Right is contiguously contained in left — left is the superset.
        return Some(AutoResolution::Superset(left_lines.to_vec()));
    }

    None
}

/// Check if `needle` appears as a contiguous block within `haystack`.
///
/// Returns `true` for empty `needle` (vacuous truth). Callers that want to
/// reject empty inputs should guard before calling.
fn is_contiguous_subset(needle: &[&str], haystack: &[&str]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() >= haystack.len() {
        return false;
    }

    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Perform a three-way merge of `left` and `right` against a common `base`.
///
/// This is a convenience wrapper that does **not** pass parent timestamps.
/// Any overlapping edits resolved via LWW will always tie-break by
/// lexicographically smaller revision ID (since empty timestamps are equal).
/// Callers that need proper timestamp-based LWW should use
/// [`three_way_merge_with_auto_resolve`] directly with `created_at` values.
#[allow(dead_code)]
pub fn three_way_merge(
    base: &str,
    left: &str,
    right: &str,
    _base_rev: &str,
    left_rev: &str,
    right_rev: &str,
) -> (String, AutoResolveStats) {
    three_way_merge_with_auto_resolve(base, left, right, left_rev, right_rev, "", "", false)
}

/// Perform a three-way merge with optional auto-resolution of conflicts.
///
/// All merges produce clean output. When auto-resolution strategies fail,
/// Last-Writer-Wins (LWW) resolution is applied: the text from the parent
/// with the later `created_at` timestamp wins; ties break by lex-smaller
/// revision ID.
///
/// If both sides changed and either is more than [`MAX_LINE_EDIT_DISTANCE`]
/// from the base, nothing is merged line by line: the LWW winner supplies the
/// whole text, counted as one LWW resolution whatever `auto_resolve` is (spec
/// §8.2.1).
///
/// Returns `(merged_content, AutoResolveStats)`.
#[allow(clippy::too_many_arguments)]
pub fn three_way_merge_with_auto_resolve(
    base: &str,
    left: &str,
    right: &str,
    left_rev: &str,
    right_rev: &str,
    left_created_at: &str,
    right_created_at: &str,
    auto_resolve: bool,
) -> (String, AutoResolveStats) {
    // Normalize so LEFT is always the lexicographically smaller rev ID.
    let (
        norm_left_rev,
        norm_right_rev,
        norm_left_content,
        norm_right_content,
        norm_left_ts,
        norm_right_ts,
    ) = if left_rev <= right_rev {
        (
            left_rev,
            right_rev,
            left,
            right,
            left_created_at,
            right_created_at,
        )
    } else {
        (
            right_rev,
            left_rev,
            right,
            left,
            right_created_at,
            left_created_at,
        )
    };

    // Last-Writer-Wins (§8.3.5): the parent with the later created_at timestamp
    // wins. Ties go to the left, which the normalization above made the
    // lex-smaller rev ID. The comparison is between the two revisions, not
    // individual hunks, so every LWW resolution in a merge has the same loser.
    let right_wins = match (
        parse_timestamp(norm_left_ts),
        parse_timestamp(norm_right_ts),
    ) {
        (Some(l), Some(r)) => r > l,
        // If parsing fails or timestamps are empty, fall back to
        // lexicographic string comparison (still correct for
        // well-formed ISO 8601 without fractional seconds).
        _ => norm_right_ts > norm_left_ts,
    };
    let lww_loser = if right_wins {
        norm_left_rev
    } else {
        norm_right_rev
    };

    if line_diff_exceeds_cap(base, norm_left_content)
        || line_diff_exceeds_cap(base, norm_right_content)
    {
        // An unchanged side, or two identical sides, leaves nothing to resolve
        // (§8.4). Only checked over the cap: below it the diff gives the same
        // answer for canonical input, and going through it keeps the output
        // for non-canonical input as it always was.
        if norm_right_content == base || norm_left_content == norm_right_content {
            return (norm_left_content.to_string(), AutoResolveStats::default());
        }
        if norm_left_content == base {
            return (norm_right_content.to_string(), AutoResolveStats::default());
        }
        let winner = if right_wins {
            norm_right_content
        } else {
            norm_left_content
        };
        let stats = AutoResolveStats {
            lww: 1,
            lww_loser: Some(lww_loser.to_string()),
            whole_document: true,
            ..Default::default()
        };
        return (winner.to_string(), stats);
    }

    let base_lines: Vec<&str> = split_lines_keep_terminator(base);
    let base_line_count = base_lines.len();

    // Compute diffs from base to each side.
    let left_chunks = diff_to_chunks(base, norm_left_content);
    let right_chunks = diff_to_chunks(base, norm_right_content);

    let left_edits = extract_edits(&left_chunks);
    let right_edits = extract_edits(&right_chunks);

    // Merge the edit lists against the base.
    let merge_chunks = merge_edits(&base_lines, &left_edits, &right_edits, base_line_count);

    let mut output = String::new();
    let mut stats = AutoResolveStats::default();

    for chunk in &merge_chunks {
        match chunk {
            MergeChunk::Stable(lines)
            | MergeChunk::BothSame(lines)
            | MergeChunk::LeftOnly(lines)
            | MergeChunk::RightOnly(lines) => {
                for line in lines {
                    output.push_str(line);
                }
            }
            MergeChunk::Conflict {
                left_lines,
                right_lines,
                base_lines,
            } => {
                // Try auto-resolution if enabled.
                if auto_resolve {
                    if let Some(resolution) = try_auto_resolve(left_lines, right_lines, base_lines)
                    {
                        resolution.update_stats(&mut stats);
                        resolution.write_to(&mut output);
                        continue;
                    }
                }

                stats.lww += 1;
                // Record which side lost so callers can tell the user where the
                // discarded text went, without recomputing the winner rule.
                if stats.lww_loser.is_none() {
                    stats.lww_loser = Some(lww_loser.to_string());
                }
                let winner_lines = if right_wins { right_lines } else { left_lines };
                for line in winner_lines {
                    output.push_str(line);
                }
            }
        }
    }

    (output, stats)
}

/// Statistics about asset list merging (Section 23.5 "Merge").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssetMergeStats {
    /// Number of paths where both sides diverged from base and had to be
    /// resolved (hash conflict, or removed-vs-modified).
    pub conflicts: usize,
    /// The specific paths counted in `conflicts`, so a caller that further
    /// filters the merged list by text membership (Section 23.3) can report
    /// a conflict count that matches what actually lands in the revision,
    /// rather than one that includes a conflict whose path turned out to be
    /// unreferenced in the merged text.
    pub conflicted_paths: Vec<String>,
}

/// 3-way merge of two revisions' asset lists against their common base,
/// per spec Section 23.5 "Merge". Returns the candidate set of paths and
/// hashes surviving the merge — callers MUST still intersect this against
/// the paths referenced in the merged Markdown text, since membership is
/// derived from the text (Section 23.3) while this function only decides,
/// for a path present on both sides, which hash wins.
///
/// Per-path rules:
/// - Unchanged on both sides (or identical on both): keep as-is.
/// - Changed on exactly one side: take the changed side (including removal).
/// - Changed on both sides to the same hash: no conflict.
/// - Changed on both sides to different hashes: conflict, resolved via
///   Last-Writer-Wins — the entry from the revision with the later
///   `created_at` wins; ties break by lexicographically smaller `rev_id`.
/// - Removed on one side, modified on the other: conflict, defaults to
///   keeping the modified version.
pub fn merge_asset_lists(
    base_assets: &[crate::objects::AssetEntry],
    left_assets: &[crate::objects::AssetEntry],
    right_assets: &[crate::objects::AssetEntry],
    left_rev: &str,
    right_rev: &str,
    left_created_at: &str,
    right_created_at: &str,
) -> (Vec<crate::objects::AssetEntry>, AssetMergeStats) {
    use std::collections::BTreeMap;

    let base_map: BTreeMap<&str, &crate::objects::AssetEntry> =
        base_assets.iter().map(|a| (a.path.as_str(), a)).collect();
    let left_map: BTreeMap<&str, &crate::objects::AssetEntry> =
        left_assets.iter().map(|a| (a.path.as_str(), a)).collect();
    let right_map: BTreeMap<&str, &crate::objects::AssetEntry> =
        right_assets.iter().map(|a| (a.path.as_str(), a)).collect();

    let mut paths: Vec<&str> = base_map
        .keys()
        .chain(left_map.keys())
        .chain(right_map.keys())
        .copied()
        .collect();
    paths.sort_unstable();
    paths.dedup();

    let mut stats = AssetMergeStats::default();
    let mut merged = Vec::new();

    for path in paths {
        let b = base_map.get(path).copied();
        let l = left_map.get(path).copied();
        let r = right_map.get(path).copied();

        let result = if l == r {
            l
        } else if l == b {
            r
        } else if r == b {
            l
        } else {
            match (l, r) {
                (Some(le), Some(re)) => {
                    stats.conflicts += 1;
                    stats.conflicted_paths.push(path.to_string());
                    Some(resolve_asset_conflict(
                        le,
                        re,
                        left_rev,
                        right_rev,
                        left_created_at,
                        right_created_at,
                    ))
                }
                (None, Some(re)) => {
                    stats.conflicts += 1;
                    stats.conflicted_paths.push(path.to_string());
                    Some(re)
                }
                (Some(le), None) => {
                    stats.conflicts += 1;
                    stats.conflicted_paths.push(path.to_string());
                    Some(le)
                }
                (None, None) => unreachable!("l == r already handled the both-None case"),
            }
        };

        if let Some(entry) = result {
            merged.push(entry.clone());
        }
    }

    merged.sort_by(|a, b| a.path.cmp(&b.path));
    (merged, stats)
}

/// Asset list for a merge revision: [`merge_asset_lists`], then keep only the
/// paths that `canonical` (the merged text) shows (Section 23.3). An entry one
/// side removed and the other left unchanged is kept if the merged text still
/// shows it. No configuration is involved: it isn't synced, so two replicas
/// could otherwise merge the same parents to different revisions. Returns the
/// sorted asset list and the stats, with conflicts limited to paths that
/// survived the text filter.
#[allow(clippy::too_many_arguments)]
pub fn merge_revision_assets(
    canonical: &str,
    base_assets: &[crate::objects::AssetEntry],
    left_assets: &[crate::objects::AssetEntry],
    right_assets: &[crate::objects::AssetEntry],
    left_rev: &str,
    right_rev: &str,
    left_created_at: &str,
    right_created_at: &str,
) -> (Vec<crate::objects::AssetEntry>, AssetMergeStats) {
    // Otherwise a path that only one side has with `.` segments looks like
    // another file.
    let [base_assets, left_assets, right_assets] =
        [base_assets, left_assets, right_assets].map(without_dot_segments);
    let (mut assets, mut stats) = merge_asset_lists(
        &base_assets,
        &left_assets,
        &right_assets,
        left_rev,
        right_rev,
        left_created_at,
        right_created_at,
    );

    // The list merge accepts a removal when the other side left the entry
    // alone, but the text that dropped the reference may have lost to LWW.
    // Membership comes from the merged text (§23.5), so put such entries back
    // and let the text decide.
    let paths = |assets: &[crate::objects::AssetEntry]| -> HashSet<String> {
        assets.iter().map(|a| a.path.clone()).collect()
    };
    let (kept, left, right) = (paths(&assets), paths(&left_assets), paths(&right_assets));
    let removed = base_assets
        .iter()
        .filter(|a| !kept.contains(&a.path))
        .filter(|a| left.contains(&a.path) || right.contains(&a.path));
    assets.extend(removed.cloned());

    let refs = references(canonical);
    assets.retain(|a| refs.contains(&a.path));
    assets.sort_by(|a, b| a.path.cmp(&b.path));

    // A conflict whose path didn't survive that never lands in the revision, so
    // it shouldn't count as a reported conflict either — otherwise the reported
    // count wouldn't match what `verso show` displays for the merge revision's
    // asset list.
    stats.conflicted_paths.retain(|p| refs.contains(p));
    stats.conflicts = stats.conflicted_paths.len();

    (assets, stats)
}

/// Return a deterministic merge timestamp: max(parent timestamps) + 1ms.
///
/// This ensures auto-merge revisions created independently by two peers from
/// the same parents get identical `created_at` values.
///
/// Falls back to `1970-01-01T00:00:00.001Z` (Unix epoch + 1ms) if no
/// timestamps can be parsed; this keeps the result deterministic (both peers
/// agree) rather than using wall-clock time, which would break convergence.
pub fn merge_timestamp(parent_timestamps: &[&str]) -> String {
    use chrono::{Datelike, Duration};

    let max_ts: Option<DateTime<Utc>> = parent_timestamps
        .iter()
        .filter_map(|s| s.parse::<DateTime<Utc>>().ok())
        .max();

    let base = max_ts.unwrap_or(DateTime::UNIX_EPOCH);
    // Guard against overflow at DateTime::MAX and against producing a year > 9999
    // (which would exceed 4-digit RFC 3339 year range). Both cases saturate to
    // base — the merge timestamp equals its max parent rather than exceeding it.
    // Unreachable in practice; determinism is preserved either way.
    let incremented = base
        .checked_add_signed(Duration::milliseconds(1))
        .filter(|dt| dt.year() <= 9999)
        .unwrap_or(base);
    incremented.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// Resolve a per-path asset hash conflict via Last-Writer-Wins (Section
/// 8.3.5, applied to assets per Section 23.5): the entry belonging to the
/// later `created_at` wins; ties break by lexicographically smaller `rev_id`.
fn resolve_asset_conflict<'a>(
    left: &'a crate::objects::AssetEntry,
    right: &'a crate::objects::AssetEntry,
    left_rev: &str,
    right_rev: &str,
    left_created_at: &str,
    right_created_at: &str,
) -> &'a crate::objects::AssetEntry {
    let cmp = match (
        parse_timestamp(left_created_at),
        parse_timestamp(right_created_at),
    ) {
        (Some(l), Some(r)) => l.cmp(&r),
        // If parsing fails or timestamps are empty, fall back to
        // lexicographic string comparison (still correct for well-formed
        // ISO 8601 without fractional seconds), mirroring the text LWW path.
        _ => left_created_at.cmp(right_created_at),
    };
    match cmp {
        std::cmp::Ordering::Greater => left,
        std::cmp::Ordering::Less => right,
        std::cmp::Ordering::Equal => {
            if left_rev <= right_rev {
                left
            } else {
                right
            }
        }
    }
}

/// Parse an ISO 8601 / RFC 3339 timestamp string into a `DateTime<Utc>`.
/// Accepts both with and without fractional seconds.
fn parse_timestamp(s: &str) -> Option<DateTime<Utc>> {
    if s.is_empty() {
        return None;
    }
    s.parse::<DateTime<Utc>>().ok()
}

/// Split a string into lines, keeping the line terminator on each line.
fn split_lines_keep_terminator(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut start = 0;
    for (i, ch) in s.char_indices() {
        if ch == '\n' {
            lines.push(&s[start..=i]);
            start = i + 1;
        }
    }
    if start < s.len() {
        lines.push(&s[start..]);
    }
    lines
}

/// Merge edits from the left and right sides against the base.
///
/// Walks through base line positions, consuming edits from each side and
/// classifying regions as stable, one-side-only, both-same, or conflict.
fn merge_edits<'a>(
    base_lines: &[&'a str],
    left_edits: &[SideEdit<'a>],
    right_edits: &[SideEdit<'a>],
    base_line_count: usize,
) -> Vec<MergeChunk<'a>> {
    let mut result = Vec::new();
    let mut base_pos: usize = 0;
    let mut li = 0;
    let mut ri = 0;

    while base_pos <= base_line_count {
        let left_edit = left_edits.get(li);
        let right_edit = right_edits.get(ri);

        let next_left = left_edit.map(|e| e.base_start).unwrap_or(base_line_count);
        let next_right = right_edit.map(|e| e.base_start).unwrap_or(base_line_count);
        let next_event = next_left.min(next_right);

        // Emit stable lines from base_pos up to next_event.
        if next_event > base_pos && base_pos < base_line_count {
            let end = next_event.min(base_line_count);
            let stable: Vec<&str> = base_lines[base_pos..end].to_vec();
            if !stable.is_empty() {
                result.push(MergeChunk::Stable(stable));
            }
            base_pos = end;
        }

        // Handle end-of-base trailing insertions.
        if base_pos >= base_line_count && next_event >= base_line_count {
            let have_left = left_edit
                .is_some_and(|e| e.base_start == base_line_count && e.base_end == base_line_count);
            let have_right = right_edit
                .is_some_and(|e| e.base_start == base_line_count && e.base_end == base_line_count);

            if have_left && have_right {
                let le = left_edit.unwrap();
                let re = right_edit.unwrap();
                if le.replacement == re.replacement {
                    result.push(MergeChunk::BothSame(le.replacement.clone()));
                } else {
                    // base_lines is empty because base_start == base_end (pure insertion,
                    // no base lines are being replaced). This correctly triggers
                    // the keep-both strategy in auto-resolve.
                    result.push(MergeChunk::Conflict {
                        left_lines: le.replacement.clone(),
                        right_lines: re.replacement.clone(),
                        base_lines: Vec::new(),
                    });
                }
                li += 1;
                ri += 1;
            } else if have_left {
                result.push(MergeChunk::LeftOnly(left_edit.unwrap().replacement.clone()));
                li += 1;
            } else if have_right {
                result.push(MergeChunk::RightOnly(
                    right_edit.unwrap().replacement.clone(),
                ));
                ri += 1;
            } else {
                break;
            }
            continue;
        }

        if base_pos >= base_line_count {
            break;
        }

        let have_left = left_edit.is_some_and(|e| e.base_start == base_pos);
        let have_right = right_edit.is_some_and(|e| e.base_start == base_pos);

        if have_left && have_right {
            // Both sides have edits starting here; collect overlapping region.
            let (left_view, right_view, base_region, final_end, new_li, new_ri) =
                collect_overlapping_edits(
                    left_edits,
                    right_edits,
                    li,
                    ri,
                    base_pos,
                    base_lines,
                    base_line_count,
                );
            li = new_li;
            ri = new_ri;

            if left_view == right_view {
                result.push(MergeChunk::BothSame(left_view));
            } else {
                result.push(MergeChunk::Conflict {
                    left_lines: left_view,
                    right_lines: right_view,
                    base_lines: base_region,
                });
            }
            base_pos = final_end;
        } else if have_left {
            let le = left_edit.unwrap();
            let right_overlaps = right_edit.is_some_and(|re| re.base_start < le.base_end);
            if right_overlaps {
                let (left_view, right_view, base_region, final_end, new_li, new_ri) =
                    collect_overlapping_edits(
                        left_edits,
                        right_edits,
                        li,
                        ri,
                        base_pos,
                        base_lines,
                        base_line_count,
                    );
                li = new_li;
                ri = new_ri;
                if left_view == right_view {
                    result.push(MergeChunk::BothSame(left_view));
                } else {
                    result.push(MergeChunk::Conflict {
                        left_lines: left_view,
                        right_lines: right_view,
                        base_lines: base_region,
                    });
                }
                base_pos = final_end;
            } else {
                result.push(MergeChunk::LeftOnly(le.replacement.clone()));
                base_pos = le.base_end;
                li += 1;
            }
        } else if have_right {
            let re = right_edit.unwrap();
            let left_overlaps = left_edit.is_some_and(|le| le.base_start < re.base_end);
            if left_overlaps {
                let (left_view, right_view, base_region, final_end, new_li, new_ri) =
                    collect_overlapping_edits(
                        left_edits,
                        right_edits,
                        li,
                        ri,
                        base_pos,
                        base_lines,
                        base_line_count,
                    );
                li = new_li;
                ri = new_ri;
                if left_view == right_view {
                    result.push(MergeChunk::BothSame(left_view));
                } else {
                    result.push(MergeChunk::Conflict {
                        left_lines: left_view,
                        right_lines: right_view,
                        base_lines: base_region,
                    });
                }
                base_pos = final_end;
            } else {
                result.push(MergeChunk::RightOnly(re.replacement.clone()));
                base_pos = re.base_end;
                ri += 1;
            }
        } else {
            // No edits here; advance one base line.
            if base_pos < base_line_count {
                result.push(MergeChunk::Stable(vec![base_lines[base_pos]]));
                base_pos += 1;
            } else {
                break;
            }
        }
    }

    result
}

/// Collect overlapping edits from both sides, expanding the base region
/// to cover all overlapping edits, and reconstruct each side's view.
///
/// Returns `(left_lines, right_lines, base_region_lines, region_end, new_left_idx, new_right_idx)`.
fn collect_overlapping_edits<'a>(
    left_edits: &[SideEdit<'a>],
    right_edits: &[SideEdit<'a>],
    mut li: usize,
    mut ri: usize,
    start: usize,
    base_lines: &[&'a str],
    base_line_count: usize,
) -> (
    Vec<&'a str>,
    Vec<&'a str>,
    Vec<&'a str>,
    usize,
    usize,
    usize,
) {
    let li_start = li;
    let ri_start = ri;
    let mut region_end = start;

    // Expand region_end by consuming all overlapping edits from both sides.
    loop {
        let mut expanded = false;

        while li < left_edits.len() && left_edits[li].base_start <= region_end {
            let new_end = left_edits[li].base_end;
            if new_end > region_end {
                region_end = new_end;
                expanded = true;
            }
            li += 1;
        }

        while ri < right_edits.len() && right_edits[ri].base_start <= region_end {
            let new_end = right_edits[ri].base_end;
            if new_end > region_end {
                region_end = new_end;
                expanded = true;
            }
            ri += 1;
        }

        if !expanded {
            break;
        }
    }

    let left_view = reconstruct_side_view(
        left_edits,
        li_start,
        li,
        start,
        region_end,
        base_lines,
        base_line_count,
    );
    let right_view = reconstruct_side_view(
        right_edits,
        ri_start,
        ri,
        start,
        region_end,
        base_lines,
        base_line_count,
    );

    let end = region_end.min(base_line_count);
    let base_region = if start < end {
        base_lines[start..end].to_vec()
    } else {
        Vec::new()
    };

    (left_view, right_view, base_region, region_end, li, ri)
}

/// Reconstruct one side's view of a base region `[region_start..region_end]`,
/// mixing that side's edits with unchanged base lines.
fn reconstruct_side_view<'a>(
    edits: &[SideEdit<'a>],
    edit_start: usize,
    edit_end: usize,
    region_start: usize,
    region_end: usize,
    base_lines: &[&'a str],
    base_line_count: usize,
) -> Vec<&'a str> {
    let mut view = Vec::new();
    let mut pos = region_start;

    for edit in edits.iter().take(edit_end).skip(edit_start) {
        // Emit unchanged base lines before this edit.
        while pos < edit.base_start && pos < base_line_count {
            view.push(base_lines[pos]);
            pos += 1;
        }
        // Emit the replacement.
        for line in &edit.replacement {
            view.push(line);
        }
        pos = edit.base_end;
    }

    // Emit any remaining unchanged base lines in the region.
    while pos < region_end && pos < base_line_count {
        view.push(base_lines[pos]);
        pos += 1;
    }

    view
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `line 0` .. `line {n-1}`, with the first `rewritten` lines replaced by
    /// `{tag} 0` ..: line edit distance `2 * rewritten` from `rewritten == 0`.
    fn rewritten_doc(n: usize, rewritten: usize, tag: &str) -> String {
        (0..n)
            .map(|i| {
                let word = if i < rewritten { tag } else { "line" };
                format!("{word} {i}\n")
            })
            .collect()
    }

    const EARLIER: &str = "2026-01-01T00:00:00Z";
    const LATER: &str = "2026-01-02T00:00:00Z";

    /// Spec Appendix A.3 Test 9, first half: at the cap, edits still merge.
    #[test]
    fn test_edit_distance_at_cap_merges_line_by_line() {
        let base = rewritten_doc(3000, 0, "");
        let left = rewritten_doc(3000, MAX_LINE_EDIT_DISTANCE / 2, "new");
        let right = base.replace("line 2999\n", "last\n");
        let expected = left.replace("line 2999\n", "last\n");
        for auto in [true, false] {
            let (out, stats) = three_way_merge_with_auto_resolve(
                &base, &left, &right, "aaa", "bbb", EARLIER, LATER, auto,
            );
            assert!(out == expected, "auto_resolve={auto}");
            assert_eq!(stats, AutoResolveStats::default());
        }
    }

    /// Spec Appendix A.3 Test 9, second half: over the cap, the LWW winner
    /// supplies the whole document, whichever side is the large one, whatever
    /// the argument order, and whether or not auto-resolution is on.
    #[test]
    fn test_edit_distance_over_cap_is_whole_document_lww() {
        let base = rewritten_doc(3000, 0, "");
        let big = rewritten_doc(3000, MAX_LINE_EDIT_DISTANCE / 2 + 1, "new");
        let small = base.replace("line 2999\n", "last\n");
        // (big's timestamp, small's timestamp, does big win?). On a tie the
        // lex-smaller rev ID, big's "aaa", wins.
        for (big_ts, small_ts, big_wins) in [
            (EARLIER, LATER, false),
            (LATER, EARLIER, true),
            (EARLIER, EARLIER, true),
        ] {
            let (winner, loser) = if big_wins {
                (&big, "bbb")
            } else {
                (&small, "aaa")
            };
            let expected = AutoResolveStats {
                lww: 1,
                lww_loser: Some(loser.to_string()),
                whole_document: true,
                ..Default::default()
            };
            for auto in [true, false] {
                let forward = three_way_merge_with_auto_resolve(
                    &base, &big, &small, "aaa", "bbb", big_ts, small_ts, auto,
                );
                let swapped = three_way_merge_with_auto_resolve(
                    &base, &small, &big, "bbb", "aaa", small_ts, big_ts, auto,
                );
                assert!(forward.0 == *winner, "big_wins={big_wins} auto={auto}");
                assert_eq!(forward.1, expected);
                assert!(forward == swapped, "big_wins={big_wins} auto={auto}");
            }
        }
    }

    /// The cap is only for merges: with one side unchanged, or both sides
    /// identical, a rewrite of any size is taken without an LWW resolution,
    /// even when the unchanged side is later.
    #[test]
    fn test_edit_distance_cap_ignored_when_nothing_to_merge() {
        let base = rewritten_doc(3000, 0, "");
        let big = rewritten_doc(3000, 3000, "new");
        for (left, right) in [(&big, &base), (&base, &big), (&big, &big)] {
            for (left_ts, right_ts) in [(EARLIER, LATER), (LATER, EARLIER)] {
                let (out, stats) = three_way_merge_with_auto_resolve(
                    &base, left, right, "aaa", "bbb", left_ts, right_ts, true,
                );
                assert!(out == big);
                assert_eq!(stats, AutoResolveStats::default());
            }
        }
    }

    /// Lone CRs are line breaks to `similar`, so non-canonical content from a
    /// non-conformant peer must count them toward the cap too.
    #[test]
    fn test_edit_distance_cap_counts_lone_cr_lines() {
        let base = rewritten_doc(3000, 0, "").replace('\n', "\r");
        let big = rewritten_doc(3000, 3000, "new").replace('\n', "\r");
        assert!(line_diff_exceeds_cap(&base, &big));
    }

    #[test]
    fn test_edit_distance_exceeds_matches_lcs() {
        // D = N + M - 2 * LCS, over every pair of short strings on two letters.
        fn distance(a: &[u32], b: &[u32]) -> usize {
            let mut lcs = vec![vec![0; b.len() + 1]; a.len() + 1];
            for i in 0..a.len() {
                for j in 0..b.len() {
                    lcs[i + 1][j + 1] = if a[i] == b[j] {
                        lcs[i][j] + 1
                    } else {
                        lcs[i][j + 1].max(lcs[i + 1][j])
                    };
                }
            }
            a.len() + b.len() - 2 * lcs[a.len()][b.len()]
        }
        let strings: Vec<Vec<u32>> = (0..=6)
            .flat_map(|len| (0..1u32 << len).map(move |bits| (len, bits)))
            .map(|(len, bits)| (0..len).map(|i| bits >> i & 1).collect())
            .collect();
        for a in &strings {
            for b in &strings {
                let d = distance(a, b);
                for max in 0..=12 {
                    assert_eq!(
                        edit_distance_exceeds(a, b, max),
                        d > max,
                        "{a:?} {b:?} max {max}"
                    );
                }
            }
        }
    }

    /// Without the cap this is quadratic: 3.25 s was measured at 20k lines, so
    /// 100k would take over a minute.
    #[test]
    fn test_large_rewrite_merges_quickly() {
        let base = rewritten_doc(100_000, 0, "");
        let left = rewritten_doc(100_000, 100_000, "left");
        let right = rewritten_doc(100_000, 100_000, "right");
        let started = std::time::Instant::now();
        let (out, stats) = three_way_merge_with_auto_resolve(
            &base, &left, &right, "aaa", "bbb", EARLIER, LATER, true,
        );
        let elapsed = started.elapsed();
        assert!(out == right);
        assert_eq!(stats.lww, 1);
        // Generous bound for debug builds on loaded machines.
        assert!(elapsed.as_secs_f64() < 20.0, "merge took {elapsed:?}");
    }

    #[test]
    fn test_clean_merge_no_changes() {
        let base = "line 1\nline 2\nline 3\n";
        let left = "line 1\nline 2\nline 3\n";
        let right = "line 1\nline 2\nline 3\n";

        let (result, _) = three_way_merge(base, left, right, "base", "aaa", "bbb");
        assert_eq!(result, "line 1\nline 2\nline 3\n");
    }

    #[test]
    fn test_clean_merge_left_only_change() {
        let base = "line 1\nline 2\nline 3\n";
        let left = "line 1\nmodified\nline 3\n";
        let right = "line 1\nline 2\nline 3\n";

        let (result, _) = three_way_merge(base, left, right, "base", "aaa", "bbb");
        assert_eq!(result, "line 1\nmodified\nline 3\n");
    }

    #[test]
    fn test_clean_merge_right_only_change() {
        let base = "line 1\nline 2\nline 3\n";
        let left = "line 1\nline 2\nline 3\n";
        let right = "line 1\nline 2\nmodified\n";

        let (result, _) = three_way_merge(base, left, right, "base", "aaa", "bbb");
        assert_eq!(result, "line 1\nline 2\nmodified\n");
    }

    #[test]
    fn test_clean_merge_both_same_change() {
        let base = "line 1\nline 2\nline 3\n";
        let left = "line 1\nmodified\nline 3\n";
        let right = "line 1\nmodified\nline 3\n";

        let (result, _) = three_way_merge(base, left, right, "base", "aaa", "bbb");
        assert_eq!(result, "line 1\nmodified\nline 3\n");
    }

    #[test]
    fn test_lww_later_timestamp_wins() {
        // Both sides edit the same line differently. Right has a later timestamp.
        let base = "line 1\nline 2\nline 3\n";
        let left = "line 1\nleft change\nline 3\n";
        let right = "line 1\nright change\nline 3\n";

        let (result, stats) = three_way_merge_with_auto_resolve(
            base,
            left,
            right,
            "aaa",
            "bbb",
            "2026-01-01T00:00:00Z",
            "2026-01-02T00:00:00Z",
            false,
        );
        assert_eq!(stats.lww, 1);
        // Right has later timestamp, so right wins
        assert!(
            result.contains("right change"),
            "later timestamp should win"
        );
        assert!(!result.contains("left change"));
        // The losing side is reported so callers can point the user at it.
        assert_eq!(stats.lww_loser.as_deref(), Some("aaa"));
    }

    #[test]
    fn test_lww_loser_is_none_without_lww() {
        // Non-overlapping edits merge cleanly, so there is no losing side.
        let base = "line 1\nline 2\nline 3\n";
        let left = "CHANGED\nline 2\nline 3\n";
        let right = "line 1\nline 2\nCHANGED\n";

        let (_result, stats) = three_way_merge_with_auto_resolve(
            base,
            left,
            right,
            "aaa",
            "bbb",
            "2026-01-01T00:00:00Z",
            "2026-01-02T00:00:00Z",
            true,
        );
        assert_eq!(stats.lww, 0);
        assert_eq!(stats.lww_loser, None);
    }

    #[test]
    fn test_lww_loser_reported_when_left_wins() {
        // Mirror of test_lww_later_timestamp_wins with the timestamps swapped,
        // so the left side wins and the right side is the reported loser. Pins
        // that the loser tracks the actual winner rather than a fixed side.
        let base = "line 1\nline 2\nline 3\n";
        let left = "line 1\nleft change\nline 3\n";
        let right = "line 1\nright change\nline 3\n";

        let (result, stats) = three_way_merge_with_auto_resolve(
            base,
            left,
            right,
            "aaa",
            "bbb",
            "2026-01-02T00:00:00Z",
            "2026-01-01T00:00:00Z",
            false,
        );
        assert_eq!(stats.lww, 1);
        assert!(result.contains("left change"));
        assert_eq!(stats.lww_loser.as_deref(), Some("bbb"));
    }

    #[test]
    fn test_lww_loser_on_timestamp_tie_is_lex_larger_rev() {
        // Equal timestamps tie-break to the lex-smaller rev ID ("aaa"), so the
        // lex-larger rev ("bbb") is the loser. Guards the tie path specifically,
        // since it is the one a caller recomputing the rule would most likely
        // get wrong.
        let base = "line 1\nline 2\nline 3\n";
        let left = "line 1\nleft change\nline 3\n";
        let right = "line 1\nright change\nline 3\n";

        let (result, stats) = three_way_merge_with_auto_resolve(
            base,
            left,
            right,
            "aaa",
            "bbb",
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:00Z",
            false,
        );
        assert_eq!(stats.lww, 1);
        assert!(result.contains("left change"), "lex-smaller rev should win");
        assert_eq!(stats.lww_loser.as_deref(), Some("bbb"));
    }

    #[test]
    fn test_lww_loser_single_value_across_multiple_hunks() {
        // LWW compares the two revisions' timestamps, not individual hunks, so
        // every LWW hunk in one merge resolves the same way and there is exactly
        // one losing side to report.
        let base = "a\nb\nc\nd\ne\n";
        let left = "a\nLEFT1\nc\nLEFT2\ne\n";
        let right = "a\nRIGHT1\nc\nRIGHT2\ne\n";

        let (result, stats) = three_way_merge_with_auto_resolve(
            base,
            left,
            right,
            "aaa",
            "bbb",
            "2026-01-01T00:00:00Z",
            "2026-01-02T00:00:00Z",
            false,
        );
        assert!(
            stats.lww >= 2,
            "expected multiple LWW hunks, got {}",
            stats.lww
        );
        assert!(result.contains("RIGHT1") && result.contains("RIGHT2"));
        assert_eq!(stats.lww_loser.as_deref(), Some("aaa"));
    }

    #[test]
    fn test_lww_equal_timestamp_lex_smaller_wins() {
        // Both sides edit the same line differently. Same timestamp → lex-smaller rev wins.
        let base = "line 1\nline 2\nline 3\n";
        let left = "line 1\nleft change\nline 3\n";
        let right = "line 1\nright change\nline 3\n";

        let (result, stats) = three_way_merge_with_auto_resolve(
            base,
            left,
            right,
            "aaa",
            "bbb",
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:00Z",
            false,
        );
        assert_eq!(stats.lww, 1);
        // Equal timestamps → lex-smaller rev ID ("aaa") wins → left content
        assert!(
            result.contains("left change"),
            "lex-smaller rev should win on tie"
        );
        assert!(!result.contains("right change"));
    }

    #[test]
    fn test_lww_rev_ordering_normalization() {
        // When left_rev > right_rev lexicographically, content is swapped to normalize.
        let base = "line 1\nline 2\nline 3\n";
        let left = "line 1\nleft change\nline 3\n";
        let right = "line 1\nright change\nline 3\n";

        // left_rev="zzz" > right_rev="aaa", so they swap: aaa becomes norm_left, zzz becomes norm_right.
        // right content is associated with "aaa" (norm_left), left content with "zzz" (norm_right).
        // Same timestamps → lex-smaller ("aaa") wins → right content.
        let (result, stats) = three_way_merge_with_auto_resolve(
            base,
            left,
            right,
            "zzz",
            "aaa",
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:00Z",
            false,
        );
        assert_eq!(stats.lww, 1);
        assert!(
            result.contains("right change"),
            "aaa (lex-smaller) content should win"
        );
    }

    #[test]
    fn test_clean_merge_non_overlapping_changes() {
        let base = "line 1\nline 2\nline 3\nline 4\n";
        let left = "LEFT\nline 2\nline 3\nline 4\n";
        let right = "line 1\nline 2\nline 3\nRIGHT\n";

        let (result, _) = three_way_merge(base, left, right, "base", "aaa", "bbb");
        assert_eq!(result, "LEFT\nline 2\nline 3\nRIGHT\n");
    }

    #[test]
    fn test_merge_with_insertion() {
        let base = "line 1\nline 3\n";
        let left = "line 1\nline 2\nline 3\n";
        let right = "line 1\nline 3\n";

        let (result, _) = three_way_merge(base, left, right, "base", "aaa", "bbb");
        assert_eq!(result, "line 1\nline 2\nline 3\n");
    }

    #[test]
    fn test_merge_with_deletion() {
        let base = "line 1\nline 2\nline 3\n";
        let left = "line 1\nline 3\n";
        let right = "line 1\nline 2\nline 3\n";

        let (result, _) = three_way_merge(base, left, right, "base", "aaa", "bbb");
        assert_eq!(result, "line 1\nline 3\n");
    }

    #[test]
    fn test_multiple_lww_resolutions() {
        let base = "a\nb\nc\nd\ne\n";
        let left = "a\nL1\nc\nL2\ne\n";
        let right = "a\nR1\nc\nR2\ne\n";

        let (result, stats) = three_way_merge_with_auto_resolve(
            base,
            left,
            right,
            "aaa",
            "bbb",
            "2026-01-01T00:00:00Z",
            "2026-01-02T00:00:00Z",
            false,
        );
        assert_eq!(stats.lww, 2);
        // Right has later timestamp, so right wins both conflicts
        assert!(result.contains("R1"));
        assert!(result.contains("R2"));
        assert!(!result.contains("L1"));
        assert!(!result.contains("L2"));
    }

    // ---- Auto-resolution tests ----

    #[test]
    fn test_auto_resolve_keep_both_insertions() {
        // Both sides insert different content at the same point.
        let base = "line 1\nline 3\n";
        let left = "line 1\nalpha\nline 3\n";
        let right = "line 1\nbeta\nline 3\n";

        let (content, stats) =
            three_way_merge_with_auto_resolve(base, left, right, "aaa", "bbb", "", "", true);
        assert_eq!(stats.keep_both, 1);
        // Both insertions kept; left (aaa) before right (bbb).
        let alpha_pos = content.find("alpha").unwrap();
        let beta_pos = content.find("beta").unwrap();
        assert!(
            alpha_pos < beta_pos,
            "left (lex-smaller rev) should come first"
        );
    }

    #[test]
    fn test_auto_resolve_keep_both_ordering() {
        // Verify deterministic ordering: lex-smaller revision ID's content first.
        // left_rev="aaa" < right_rev="bbb", so left content comes first.
        let base = "line 1\nline 3\n";
        let left = "line 1\nzebra\nline 3\n";
        let right = "line 1\naardvark\nline 3\n";

        let (content, stats) =
            three_way_merge_with_auto_resolve(base, left, right, "aaa", "bbb", "", "", true);
        assert_eq!(stats.keep_both, 1);
        {
            let zebra_pos = content.find("zebra").unwrap();
            let aardvark_pos = content.find("aardvark").unwrap();
            assert!(
                zebra_pos < aardvark_pos,
                "lex-smaller revision's content (left/aaa) should come first"
            );
        }
    }

    #[test]
    fn test_auto_resolve_keep_both_disabled() {
        // With auto-resolve disabled, insertions at same point use LWW.
        let base = "line 1\nline 3\n";
        let left = "line 1\nalpha\nline 3\n";
        let right = "line 1\nbeta\nline 3\n";

        let (result, stats) =
            three_way_merge_with_auto_resolve(base, left, right, "aaa", "bbb", "", "", false);
        assert_eq!(stats.lww, 1);
        // Equal timestamps (both empty) → lex-smaller rev wins → left content
        assert!(result.contains("alpha"));
    }

    #[test]
    fn test_auto_resolve_whitespace_conflict() {
        // Left changes indentation, right changes content.
        let base = "  hello world\n";
        let left = "    hello world\n"; // changed indentation
        let right = "  hello universe\n"; // changed content

        let (content, stats) =
            three_way_merge_with_auto_resolve(base, left, right, "aaa", "bbb", "", "", true);
        assert_eq!(stats.whitespace, 1);
        assert!(
            content.contains("universe"),
            "content change should win over whitespace"
        );
    }

    #[test]
    fn test_auto_resolve_sub_line_merge() {
        // Both sides edit the same line but in different word regions.
        let base = "the quick brown fox\n";
        let left = "the slow brown fox\n"; // changed "quick" -> "slow"
        let right = "the quick brown cat\n"; // changed "fox" -> "cat"

        let (content, stats) =
            three_way_merge_with_auto_resolve(base, left, right, "aaa", "bbb", "", "", true);
        assert_eq!(stats.sub_line, 1);
        assert!(
            content.contains("slow") && content.contains("cat"),
            "both word-level changes should be merged: got {}",
            content
        );
    }

    #[test]
    fn test_auto_resolve_sub_line_overlap_uses_lww() {
        // Both sides edit the same word — resolved by LWW.
        let base = "the quick brown fox\n";
        let left = "the slow brown fox\n";
        let right = "the fast brown fox\n";

        let (result, stats) = three_way_merge_with_auto_resolve(
            base,
            left,
            right,
            "aaa",
            "bbb",
            "2026-01-01T00:00:00Z",
            "2026-01-02T00:00:00Z",
            true,
        );
        assert_eq!(stats.sub_line, 0);
        assert_eq!(stats.lww, 1);
        // Right has later timestamp → right wins
        assert!(result.contains("fast"));
        assert!(!result.contains("slow"));
    }

    #[test]
    fn test_sub_line_insertion_before_a_changed_word() {
        // (base, change, insertion, merged), the same for both orders of the revision IDs.
        let cases = [
            ("a b c\n", "a X c\n", "a new b c\n", "a new X c\n"),
            ("a b c\n", "a c\n", "a new b c\n", "a new c\n"),
            ("a b c d\n", "a d\n", "a new b c d\n", "a new d\n"),
            ("a b\n", "X b\n", "new a b\n", "new X b\n"),
            ("a b\n", "a X\n", "a new b\n", "a new X\n"),
            // After the changed word, the insertion comes second.
            ("a b c\n", "a X c\n", "a b new c\n", "a X new c\n"),
        ];
        for (base, change, insertion, merged) in cases {
            for (change_rev, insertion_rev) in [("aaa", "bbb"), ("bbb", "aaa")] {
                let (content, stats) = three_way_merge_with_auto_resolve(
                    base,
                    change,
                    insertion,
                    change_rev,
                    insertion_rev,
                    "",
                    "",
                    true,
                );
                assert_eq!(content, merged, "{change:?} is {change_rev}");
                assert_eq!((stats.sub_line, stats.total()), (1, 1), "{change:?}");
            }
        }
    }

    #[test]
    fn test_sub_line_same_edit_on_both_sides_is_made_once() {
        // (base, left, right, merged), the same for both orders of the revision IDs.
        let cases = [
            // Inserted, replaced and deleted.
            (
                "a b c d\n",
                "a new b c D\n",
                "a new b C d\n",
                "a new b C D\n",
            ),
            ("a b c d e\n", "a X c D e\n", "a X c d E\n", "a X c D E\n"),
            ("a b c d e\n", "a c D e\n", "a c d E\n", "a c D E\n"),
            // Several words, and several edits.
            (
                "a b c d\n",
                "x y a b c D\n",
                "x y a b C d\n",
                "x y a b C D\n",
            ),
            ("a b c d e\n", "x a c D e\n", "x a c d E\n", "x a c D E\n"),
            // One side made no other change.
            (
                "a b c d\n",
                "a new b c d\n",
                "a new b c D\n",
                "a new b c D\n",
            ),
            // At the end of the line, with the newline.
            ("a b c d\n", "A b c X\n", "a B c X\n", "A B c X\n"),
        ];
        for (base, left, right, merged) in cases {
            for (left_rev, right_rev) in [("aaa", "bbb"), ("bbb", "aaa")] {
                let (content, stats) = three_way_merge_with_auto_resolve(
                    base, left, right, left_rev, right_rev, "", "", true,
                );
                assert_eq!(content, merged, "{left:?} is {left_rev}");
                assert_eq!((stats.sub_line, stats.total()), (1, 1), "{left:?}");
            }
        }
    }

    #[test]
    fn test_sub_line_insertion_after_a_deletion_is_at_its_place() {
        // `similar` reports the insertion of these sides one word too early.
        let base = "Update the docs today.\n";
        let side = "the tests and the docs today.\n";
        let cases = [
            (
                base,
                side,
                "Update the docs tomorrow.\n",
                "the tests and the docs tomorrow.\n",
            ),
            (
                base,
                side,
                "the docs tomorrow.\n",
                "the tests and the docs tomorrow.\n",
            ),
            ("a b z\n", "a b b z\n", "b b z\n", "b b z\n"),
        ];
        for (base, left, right, merged) in cases {
            for (left_rev, right_rev) in [("aaa", "bbb"), ("bbb", "aaa")] {
                let (content, stats) = three_way_merge_with_auto_resolve(
                    base, left, right, left_rev, right_rev, "", "", true,
                );
                assert_eq!(content, merged, "{right:?} is {right_rev}");
                assert_eq!((stats.sub_line, stats.total()), (1, 1), "{right:?}");
            }
        }
    }

    #[test]
    fn test_sub_line_partly_same_edits_are_not_joined() {
        // Insertions are both kept, the one of the smaller revision ID first.
        let merge = |left, right| {
            three_way_merge_with_auto_resolve(
                "a b c d\n",
                left,
                right,
                "aaa",
                "bbb",
                "2026-01-01T00:00:00Z",
                "2026-01-02T00:00:00Z",
                true,
            )
        };
        let (content, stats) = merge("a new b c D\n", "a new big b C d\n");
        assert_eq!(content, "a new new big b C D\n");
        assert_eq!((stats.sub_line, stats.total()), (1, 1));
        let (content, _) = merge("a new big b C d\n", "a new b c D\n");
        assert_eq!(content, "a new big new b C D\n");

        // Replacements and deletions overlap, so the later side wins.
        for (left, right) in [
            ("a X c D\n", "a X Y c d\n"), // the same word, partly the same new words
            ("a X c D\n", "a X Y C d\n"), // and the next word too
            ("a c D\n", "a d\n"),         // one deletion is longer
            ("a c D\n", "a X C d\n"),     // deleted and replaced
            ("a X c D\n", "a X C d\n"),   // the next word too, which makes it one longer edit
        ] {
            let (content, stats) = merge(left, right);
            assert_eq!(content, right);
            assert_eq!((stats.lww, stats.total()), (1, 1), "{left:?}");
        }
    }

    #[test]
    fn test_auto_resolve_superset() {
        // One side adds a line that's a superset of the other's change.
        let base = "line 1\nline 2\nline 3\n";
        let left = "line 1\nchanged\nline 3\n";
        let right = "line 1\nchanged\nextra\nline 3\n";

        let (content, stats) =
            three_way_merge_with_auto_resolve(base, left, right, "aaa", "bbb", "", "", true);
        assert_eq!(stats.superset, 1);
        assert!(content.contains("changed"));
        assert!(content.contains("extra"));
    }

    #[test]
    fn test_auto_resolve_stats_multiple() {
        // Two separate conflicts, each auto-resolvable:
        // 1. Both sides insert at the same point (between line 1 and line 3) -> keep-both
        // 2. Both sides edit line 5 but one only changes whitespace -> whitespace strategy
        let base = "line 1\nline 2\nline 3\nline 4\n  hello world\nline 6\n";
        let left = "line 1\nline 2\nleft-insert\nline 3\nline 4\n  HELLO world\nline 6\n";
        let right = "line 1\nline 2\nright-insert\nline 3\nline 4\n    hello world\nline 6\n";

        let (content, stats) =
            three_way_merge_with_auto_resolve(base, left, right, "aaa", "bbb", "", "", true);
        assert_eq!(stats.keep_both, 1, "expected 1 keep-both, got {:?}", stats);
        assert_eq!(
            stats.whitespace, 1,
            "expected 1 whitespace, got {:?}",
            stats
        );
        assert_eq!(stats.total(), 2);
        assert!(
            content.contains("left-insert"),
            "should keep left insertion"
        );
        assert!(
            content.contains("right-insert"),
            "should keep right insertion"
        );
        assert!(
            content.contains("HELLO"),
            "content change should win over whitespace"
        );
    }

    #[test]
    fn test_is_contiguous_subset() {
        assert!(is_contiguous_subset(&["a"], &["a", "b", "c"]));
        assert!(is_contiguous_subset(&["a", "b"], &["a", "b", "c"]));
        assert!(is_contiguous_subset(&["b", "c"], &["a", "b", "c"]));
        assert!(!is_contiguous_subset(&["a", "c"], &["a", "b", "c"])); // not contiguous
        assert!(!is_contiguous_subset(&["a", "b", "c"], &["a", "b", "c"])); // equal length
        assert!(is_contiguous_subset(&[], &["a"]));
    }

    #[test]
    fn test_sub_line_merge_no_break_space() {
        // U+00A0 NO-BREAK SPACE is a whitespace split point per spec §8.3.3.
        // Change the word *before* NBSP on the left, and the word *after* NBSP on the right.
        let base = "the quick\u{00A0}brown fox\n";
        let left = "the slow\u{00A0}brown fox\n"; // changed "quick" -> "slow" (before NBSP)
        let right = "the quick\u{00A0}red fox\n"; // changed "brown" -> "red" (after NBSP)

        let (content, stats) =
            three_way_merge_with_auto_resolve(base, left, right, "aaa", "bbb", "", "", true);
        assert_eq!(stats.sub_line, 1);
        assert!(
            content.contains("slow") && content.contains("red"),
            "both word-level changes should merge across no-break space: got {}",
            content
        );
    }

    #[test]
    fn test_sub_line_merge_ideographic_space() {
        // U+3000 IDEOGRAPHIC SPACE is a whitespace split point per spec §8.3.3.
        let base = "hello\u{3000}world\u{3000}test\n";
        let left = "goodbye\u{3000}world\u{3000}test\n"; // changed "hello" -> "goodbye"
        let right = "hello\u{3000}world\u{3000}done\n"; // changed "test" -> "done"

        let (content, stats) =
            three_way_merge_with_auto_resolve(base, left, right, "aaa", "bbb", "", "", true);
        assert_eq!(stats.sub_line, 1);
        assert!(
            content.contains("goodbye") && content.contains("done"),
            "both word-level changes should merge across ideographic space: got {}",
            content
        );
    }

    #[test]
    fn test_sub_line_merge_punctuation_not_split() {
        // Punctuation is NOT a split point — "don't" is one token.
        // Both sides edit the same token "don't", so sub-line merge should fail (overlap).
        let base = "I don't know\n";
        let left = "I won't know\n"; // changed "don't" -> "won't"
        let right = "I can't know\n"; // changed "don't" -> "can't"

        let (_, stats) = three_way_merge_with_auto_resolve(
            base,
            left,
            right,
            "aaa",
            "bbb",
            "2026-01-01T00:00:00Z",
            "2026-01-02T00:00:00Z",
            true,
        );
        // Both edit the same word token, so sub-line merge shouldn't apply
        assert_eq!(stats.sub_line, 0, "punctuation should not split tokens");
        assert_eq!(stats.lww, 1, "should fall back to LWW");
    }

    #[test]
    fn test_sub_line_merge_thin_space() {
        // U+2009 THIN SPACE is in the U+2000–U+200A range per spec §8.3.3.
        let base = "cost\u{2009}10\u{2009}USD\n";
        let left = "cost\u{2009}20\u{2009}USD\n"; // changed "10" -> "20"
        let right = "cost\u{2009}10\u{2009}EUR\n"; // changed "USD" -> "EUR"

        let (content, stats) =
            three_way_merge_with_auto_resolve(base, left, right, "aaa", "bbb", "", "", true);
        assert_eq!(stats.sub_line, 1);
        assert!(
            content.contains("20") && content.contains("EUR"),
            "both word-level changes should merge across thin space: got {}",
            content
        );
    }

    #[test]
    fn test_whitespace_only_with_no_break_space() {
        // Changing regular space to no-break space is whitespace-only per spec §8.3.2.
        let base = "hello world\n";
        let left = "hello\u{00A0}world\n"; // changed space to no-break space
        let right = "hello universe\n"; // changed content

        let (content, stats) =
            three_way_merge_with_auto_resolve(base, left, right, "aaa", "bbb", "", "", true);
        assert_eq!(stats.whitespace, 1);
        assert_eq!(stats.lww, 0, "whitespace strategy should fire, not LWW");
        assert!(
            content.contains("universe"),
            "content change should win over whitespace-only (no-break space): got {}",
            content
        );
    }

    // ---- Criss-cross / multi-LCA merge simulation ----
    // The three_way_merge function takes a single base, so criss-cross scenarios
    // are tested by simulating iterated merges that produce different base choices.
    // Base selection itself (Section 9) is tested in graph.rs.

    #[test]
    fn test_merge_criss_cross_iterated() {
        // Simulate criss-cross:
        //   base → A (left edits line 2), base → B (right edits line 4)
        //   merge1 = merge(base, A, B) → M1
        //   merge2 = merge(base, B, A) → M2  (same content, different "perspective")
        // Then merge M1 and M2 with base = A (or B). Should produce same result.
        let base = "line 1\nline 2\nline 3\nline 4\nline 5\n";
        let a = "line 1\nA-edit\nline 3\nline 4\nline 5\n";
        let b = "line 1\nline 2\nline 3\nB-edit\nline 5\n";

        // First merge: base + A + B
        let (m1, _) = three_way_merge(base, a, b, "base", "aaa", "bbb");
        assert!(m1.contains("A-edit") && m1.contains("B-edit"));

        // Second merge: base + B + A (reversed)
        let (m2, _) = three_way_merge(base, b, a, "base", "bbb", "aaa");
        assert!(m2.contains("A-edit") && m2.contains("B-edit"));

        // Both merges should produce identical content (deterministic)
        assert_eq!(m1, m2, "criss-cross merges should be deterministic");

        // Now merge the two merge results using m1 as base (simulating criss-cross LCA)
        let (final_merge, _) = three_way_merge(&m1, &m1, &m2, "m1", "m1id", "m2id");
        assert_eq!(
            final_merge, m1,
            "merging identical content should be identity"
        );
    }

    #[test]
    fn test_merge_criss_cross_with_conflicts() {
        // Criss-cross where both sides edit the same line differently
        let base = "line 1\nshared\nline 3\n";
        let a = "line 1\nA-version\nline 3\n";
        let b = "line 1\nB-version\nline 3\n";

        // Merge A and B → LWW picks one
        let (m1, stats1) = three_way_merge_with_auto_resolve(
            base,
            a,
            b,
            "aaa",
            "bbb",
            "2026-01-01T00:00:00Z",
            "2026-01-02T00:00:00Z",
            false,
        );
        assert_eq!(stats1.lww, 1);
        assert!(m1.contains("B-version"), "later timestamp should win");

        // Merge B and A (reversed arguments, but same revs)
        let (m2, stats2) = three_way_merge_with_auto_resolve(
            base,
            b,
            a,
            "bbb",
            "aaa",
            "2026-01-02T00:00:00Z",
            "2026-01-01T00:00:00Z",
            false,
        );
        assert_eq!(stats2.lww, 1);
        // Same result regardless of argument order (normalized by rev ID)
        assert_eq!(
            m1, m2,
            "merge should be deterministic regardless of argument order"
        );
    }

    #[test]
    fn test_merge_n_way_sequential() {
        // Simulate N-way merge by chaining pairwise merges:
        // base → A edits line 1, B edits line 3, C edits line 5
        let base = "line 1\nline 2\nline 3\nline 4\nline 5\n";
        let a = "A-edit\nline 2\nline 3\nline 4\nline 5\n";
        let b = "line 1\nline 2\nB-edit\nline 4\nline 5\n";
        let c = "line 1\nline 2\nline 3\nline 4\nC-edit\n";

        // Merge A and B
        let (ab, _) = three_way_merge(base, a, b, "base", "aaa", "bbb");
        assert!(ab.contains("A-edit") && ab.contains("B-edit"));

        // Merge AB with C
        let (abc, _) = three_way_merge(base, &ab, c, "base", "ab_id", "ccc");
        assert!(
            abc.contains("A-edit") && abc.contains("B-edit") && abc.contains("C-edit"),
            "all three edits should be present: {}",
            abc
        );
    }

    #[test]
    fn test_merge_n_way_different_order() {
        // Same scenario but merge in different order: (B+C) then (BC+A)
        let base = "line 1\nline 2\nline 3\nline 4\nline 5\n";
        let a = "A-edit\nline 2\nline 3\nline 4\nline 5\n";
        let b = "line 1\nline 2\nB-edit\nline 4\nline 5\n";
        let c = "line 1\nline 2\nline 3\nline 4\nC-edit\n";

        // Merge B and C
        let (bc, _) = three_way_merge(base, b, c, "base", "bbb", "ccc");
        assert!(bc.contains("B-edit") && bc.contains("C-edit"));

        // Merge BC with A
        let (bca, _) = three_way_merge(base, &bc, a, "base", "bc_id", "aaa");
        assert!(
            bca.contains("A-edit") && bca.contains("B-edit") && bca.contains("C-edit"),
            "all edits should be present regardless of merge order: {}",
            bca
        );
    }

    #[test]
    fn test_merge_empty_base() {
        // Merge when base is empty — both sides are pure insertions
        let base = "";
        let left = "new content from left\n";
        let right = "new content from right\n";

        let (result, stats) =
            three_way_merge_with_auto_resolve(base, left, right, "aaa", "bbb", "", "", true);
        // Both sides insert into empty doc → keep-both
        assert_eq!(stats.keep_both, 1);
        assert!(result.contains("left") && result.contains("right"));
    }

    #[test]
    fn test_keep_both_into_blank_line_base_issue_475() {
        // Two independent `verso new` roots share the canonical empty document
        // "\n" (spec §3.4). Each author replaces that blank line with content;
        // §8.3.1 treats the blank-only base as empty, so both sides survive.
        let base = "\n";
        let left = "Alpha line\n";
        let right = "Bravo line\n";

        // Right is later, so LWW would have picked "Bravo line" alone.
        let (result, stats) = three_way_merge_with_auto_resolve(
            base,
            left,
            right,
            "1a56f14d8fa7",
            "c32bb8be939c",
            "2026-01-01T00:00:00Z",
            "2026-01-02T00:00:00Z",
            true,
        );
        assert_eq!(result, "Alpha line\nBravo line\n");
        assert_eq!(stats.keep_both, 1);
        assert_eq!(stats.lww, 0);
        assert_eq!(stats.lww_loser, None);

        // Argument order does not matter: lex-smaller rev ID still goes first.
        let (swapped, _) = three_way_merge_with_auto_resolve(
            base,
            right,
            left,
            "c32bb8be939c",
            "1a56f14d8fa7",
            "2026-01-02T00:00:00Z",
            "2026-01-01T00:00:00Z",
            true,
        );
        assert_eq!(swapped, result);
    }

    #[test]
    fn test_keep_both_blank_line_base_disabled_uses_lww() {
        // With auto-resolve off, §8.3.1 is skipped and LWW applies as before.
        let (result, stats) = three_way_merge_with_auto_resolve(
            "\n",
            "Alpha line\n",
            "Bravo line\n",
            "aaa",
            "bbb",
            "2026-01-01T00:00:00Z",
            "2026-01-02T00:00:00Z",
            false,
        );
        assert_eq!(result, "Bravo line\n");
        assert_eq!(stats.lww, 1);
    }

    #[test]
    fn test_keep_both_multi_blank_line_base() {
        // A run of several blank lines between two stable sections is the same
        // situation as an empty document: both sides replacing the run with
        // different content keep both.
        let base = "# A\n\n\n# B\n";
        let left = "# A\nleft text\n# B\n";
        let right = "# A\nright text\n# B\n";

        let (result, stats) =
            three_way_merge_with_auto_resolve(base, left, right, "aaa", "bbb", "", "", true);
        assert_eq!(result, "# A\nleft text\nright text\n# B\n");
        assert_eq!(stats.keep_both, 1);
        assert_eq!(stats.lww, 0);
    }

    #[test]
    fn test_non_blank_base_region_still_conflicts() {
        // A base region containing any non-blank line is not an insertion
        // point; this still falls through to LWW.
        let base = "# A\n\nold\n\n# B\n";
        let left = "# A\nleft text\n# B\n";
        let right = "# A\nright text\n# B\n";

        let (result, stats) = three_way_merge_with_auto_resolve(
            base,
            left,
            right,
            "aaa",
            "bbb",
            "2026-01-01T00:00:00Z",
            "2026-01-02T00:00:00Z",
            true,
        );
        assert_eq!(result, "# A\nright text\n# B\n");
        assert_eq!(stats.keep_both, 0);
        assert_eq!(stats.lww, 1);
    }

    #[test]
    fn test_is_blank_region() {
        assert!(is_blank_region(&[]));
        assert!(is_blank_region(&["\n"]));
        assert!(is_blank_region(&["\n", "\n", "\n"]));
        assert!(!is_blank_region(&["\n", "x\n"]));
        // A hard-break line survives canonicalization (§3.3) and is not blank.
        assert!(!is_blank_region(&["  \n"]));
    }

    #[test]
    fn test_blank_line_base_superset_side_uses_superset_rule() {
        // Both authors start from the empty root with the same heading; one
        // goes further. Keeping both would duplicate the heading, so case 2
        // steps aside and §8.3.4 takes the longer side.
        let (result, stats) = three_way_merge_with_auto_resolve(
            "\n",
            "# Title\n",
            "# Title\n\nBody\n",
            "aaa",
            "bbb",
            "",
            "",
            true,
        );
        assert_eq!(result, "# Title\n\nBody\n");
        assert_eq!(stats.superset, 1);
        assert_eq!(stats.keep_both, 0);
    }

    #[test]
    fn test_blank_line_base_partially_shared_lines_not_deduplicated() {
        // Sides share a line but neither is a contiguous block of the other,
        // so case 2 keeps both verbatim and the shared line appears twice
        // (spec §8.3.1). Pinned so property tests don't assume otherwise.
        let (result, stats) =
            three_way_merge_with_auto_resolve("\n", "X\nY\n", "Y\nZ\n", "aaa", "bbb", "", "", true);
        assert_eq!(result, "X\nY\nY\nZ\n");
        assert_eq!(stats.keep_both, 1);
    }

    #[test]
    fn test_blank_line_base_touching_edits_do_not_start_region() {
        // Spec A.3 Test 4f. Left keeps the blank line and inserts after it;
        // right replaces it. The edits touch but do not overlap, so no region
        // forms and each applies on its own: right's replacement, then left's
        // insertion. Touching only expands a region that already exists.
        for auto in [true, false] {
            let (result, stats) = three_way_merge_with_auto_resolve(
                "\n",
                "\nAlpha\n",
                "Bravo\n",
                "aaa",
                "bbb",
                "",
                "",
                auto,
            );
            assert_eq!(result, "Bravo\nAlpha\n");
            assert_eq!(stats.total(), 0);
        }
    }

    #[test]
    fn test_blank_line_base_partial_overlap_keeps_side_views() {
        // Left replaces only the first of three blank lines, right replaces all
        // three. The region spans all three, and each side's text for it
        // includes the base lines that side left alone.
        let (result, stats) = three_way_merge_with_auto_resolve(
            "# A\n\n\n\n# B\n",
            "# A\nL\n\n\n# B\n",
            "# A\nR\n# B\n",
            "aaa",
            "bbb",
            "",
            "",
            true,
        );
        assert_eq!(result, "# A\nL\n\n\nR\n# B\n");
        assert_eq!(stats.keep_both, 1);
        assert_eq!(stats.lww, 0);
    }

    #[test]
    fn test_blank_line_base_nbsp_only_side_is_whitespace() {
        // U+00A0 is whitespace per the §8.3.3 table, so a side holding only
        // NBSP has no content and case 2 does not apply.
        let (_, stats) = three_way_merge_with_auto_resolve(
            "\n",
            "\u{00A0}\n",
            "Bravo\n",
            "aaa",
            "bbb",
            "",
            "",
            true,
        );
        assert_eq!(stats.keep_both, 0);
    }

    #[test]
    fn test_blank_line_base_trailing_region() {
        // Blank region at end of document.
        let (result, stats) = three_way_merge_with_auto_resolve(
            "x\n\n", "x\nL\n", "x\nR\n", "aaa", "bbb", "", "", true,
        );
        assert_eq!(result, "x\nL\nR\n");
        assert_eq!(stats.keep_both, 1);
    }

    #[test]
    fn test_blank_line_base_whitespace_side_uses_whitespace_rule() {
        // One side only turned the blank line into whitespace (a hard break
        // survives canonicalization); the other wrote content. That is a
        // §8.3.2 whitespace-only conflict, not a keep-both insertion.
        let (result, stats) =
            three_way_merge_with_auto_resolve("\n", "  \n", "Bravo\n", "aaa", "bbb", "", "", true);
        assert_eq!(result, "Bravo\n");
        assert_eq!(stats.whitespace, 1);
        assert_eq!(stats.keep_both, 0);
    }

    #[test]
    fn test_merge_empty_left_and_right() {
        // Both sides delete everything
        let base = "line 1\nline 2\n";
        let left = "";
        let right = "";

        let (result, _) = three_way_merge(base, left, right, "base", "aaa", "bbb");
        assert_eq!(result, "", "both sides deleting should produce empty");
    }

    #[test]
    fn test_merge_one_side_empty() {
        // Left deletes all, right keeps
        let base = "line 1\nline 2\n";
        let left = "";
        let right = "line 1\nline 2\n";

        let (result, _) = three_way_merge(base, left, right, "base", "aaa", "bbb");
        assert_eq!(result, "", "left deletion should win");
    }

    #[test]
    fn test_merge_large_non_overlapping() {
        // Many non-overlapping changes across a larger document
        let mut base_lines = Vec::new();
        for i in 0..20 {
            base_lines.push(format!("line {}", i));
        }
        let base = base_lines.join("\n") + "\n";

        let mut left_lines = base_lines.clone();
        left_lines[2] = "LEFT-2".to_string();
        left_lines[7] = "LEFT-7".to_string();
        left_lines[15] = "LEFT-15".to_string();
        let left = left_lines.join("\n") + "\n";

        let mut right_lines = base_lines.clone();
        right_lines[5] = "RIGHT-5".to_string();
        right_lines[10] = "RIGHT-10".to_string();
        right_lines[18] = "RIGHT-18".to_string();
        let right = right_lines.join("\n") + "\n";

        let (result, stats) = three_way_merge(&base, &left, &right, "base", "aaa", "bbb");
        assert_eq!(stats.lww, 0, "no conflicts expected");
        assert!(result.contains("LEFT-2"));
        assert!(result.contains("LEFT-7"));
        assert!(result.contains("LEFT-15"));
        assert!(result.contains("RIGHT-5"));
        assert!(result.contains("RIGHT-10"));
        assert!(result.contains("RIGHT-18"));
    }

    #[test]
    fn test_merge_adjacent_changes() {
        // Both sides edit adjacent lines (not the same line)
        let base = "line 1\nline 2\nline 3\nline 4\n";
        let left = "line 1\nLEFT\nline 3\nline 4\n";
        let right = "line 1\nline 2\nRIGHT\nline 4\n";

        let (result, stats) = three_way_merge(base, left, right, "base", "aaa", "bbb");
        assert_eq!(stats.lww, 0, "adjacent changes should merge cleanly");
        assert!(result.contains("LEFT") && result.contains("RIGHT"));
    }

    fn asset(path: &str, hash: &str) -> crate::objects::AssetEntry {
        crate::objects::AssetEntry {
            path: path.to_string(),
            hash: hash.to_string(),
            size: 1,
        }
    }

    #[test]
    fn test_merge_asset_lists_union_of_distinct_additions() {
        // Each side added a different path relative to an empty base.
        let (merged, stats) = merge_asset_lists(
            &[],
            &[asset("assets/a.png", "aaa")],
            &[asset("assets/b.png", "bbb")],
            "left-rev",
            "right-rev",
            "2026-01-01T00:00:00.000Z",
            "2026-01-01T00:00:00.000Z",
        );
        assert_eq!(stats.conflicts, 0);
        assert_eq!(
            merged,
            vec![asset("assets/a.png", "aaa"), asset("assets/b.png", "bbb")]
        );
    }

    #[test]
    fn test_merge_asset_lists_unchanged_on_both_sides_is_kept() {
        let base = vec![asset("assets/a.png", "aaa")];
        let (merged, stats) = merge_asset_lists(
            &base,
            &base,
            &base,
            "left-rev",
            "right-rev",
            "2026-01-01T00:00:00.000Z",
            "2026-01-01T00:00:00.000Z",
        );
        assert_eq!(stats.conflicts, 0);
        assert_eq!(merged, base);
    }

    #[test]
    fn test_merge_asset_lists_same_hash_both_sides_no_conflict() {
        // Both sides independently change the same path to the identical
        // hash — spec §23.5 says this is "no conflict", not a tie to break.
        let base = vec![asset("assets/a.png", "base-hash")];
        let left = vec![asset("assets/a.png", "new-hash")];
        let right = vec![asset("assets/a.png", "new-hash")];

        let (merged, stats) = merge_asset_lists(
            &base,
            &left,
            &right,
            "left-rev",
            "right-rev",
            "2026-01-01T00:00:00.000Z",
            "2026-06-01T00:00:00.000Z",
        );
        assert_eq!(stats.conflicts, 0);
        assert!(stats.conflicted_paths.is_empty());
        assert_eq!(merged, vec![asset("assets/a.png", "new-hash")]);
    }

    #[test]
    fn test_merge_asset_lists_conflict_resolved_by_later_timestamp() {
        let base = vec![asset("assets/a.png", "base-hash")];
        let left = vec![asset("assets/a.png", "left-hash")];
        let right = vec![asset("assets/a.png", "right-hash")];

        let (merged, stats) = merge_asset_lists(
            &base,
            &left,
            &right,
            "left-rev",
            "right-rev",
            "2026-01-01T00:00:00.000Z",
            "2026-06-01T00:00:00.000Z",
        );
        assert_eq!(stats.conflicts, 1);
        assert_eq!(merged, vec![asset("assets/a.png", "right-hash")]);
    }

    #[test]
    fn test_merge_asset_lists_conflict_tie_broken_by_lex_smaller_rev_id() {
        let base = vec![asset("assets/a.png", "base-hash")];
        let left = vec![asset("assets/a.png", "left-hash")];
        let right = vec![asset("assets/a.png", "right-hash")];

        // Equal timestamps: the entry belonging to the lexicographically
        // smaller rev_id wins, regardless of which side ("left"/"right")
        // supplied it.
        let (merged, _) = merge_asset_lists(
            &base,
            &left,
            &right,
            "aaa-rev",
            "zzz-rev",
            "2026-01-01T00:00:00.000Z",
            "2026-01-01T00:00:00.000Z",
        );
        assert_eq!(merged, vec![asset("assets/a.png", "left-hash")]);

        let (merged_swapped, _) = merge_asset_lists(
            &base,
            &left,
            &right,
            "zzz-rev",
            "aaa-rev",
            "2026-01-01T00:00:00.000Z",
            "2026-01-01T00:00:00.000Z",
        );
        assert_eq!(merged_swapped, vec![asset("assets/a.png", "right-hash")]);
    }

    #[test]
    fn test_merge_asset_lists_symmetric_under_swapped_parents() {
        let base = vec![asset("assets/a.png", "base-hash")];
        let left = vec![asset("assets/a.png", "left-hash")];
        let right = vec![asset("assets/a.png", "right-hash")];

        let (merged, _) = merge_asset_lists(
            &base,
            &left,
            &right,
            "rev-A",
            "rev-B",
            "2026-01-01T00:00:00.000Z",
            "2026-06-01T00:00:00.000Z",
        );
        // Swap which side is "left" and which is "right" entirely — same
        // logical inputs, opposite argument order — and expect the same
        // winning hash.
        let (merged_swapped, _) = merge_asset_lists(
            &base,
            &right,
            &left,
            "rev-B",
            "rev-A",
            "2026-06-01T00:00:00.000Z",
            "2026-01-01T00:00:00.000Z",
        );
        assert_eq!(merged, merged_swapped);
        assert_eq!(merged, vec![asset("assets/a.png", "right-hash")]);
    }

    #[test]
    fn test_merge_asset_lists_removed_vs_unchanged_accepts_removal() {
        let base = vec![asset("assets/a.png", "aaa")];
        let left: Vec<crate::objects::AssetEntry> = vec![]; // removed
        let right = base.clone(); // unchanged

        let (merged, stats) = merge_asset_lists(
            &base,
            &left,
            &right,
            "left-rev",
            "right-rev",
            "2026-01-01T00:00:00.000Z",
            "2026-01-01T00:00:00.000Z",
        );
        assert_eq!(stats.conflicts, 0);
        assert_eq!(merged, vec![]);
    }

    #[test]
    fn test_merge_asset_lists_removed_vs_modified_keeps_modified() {
        let base = vec![asset("assets/a.png", "base-hash")];
        let left: Vec<crate::objects::AssetEntry> = vec![]; // removed
        let right = vec![asset("assets/a.png", "modified-hash")]; // modified

        let (merged, stats) = merge_asset_lists(
            &base,
            &left,
            &right,
            "left-rev",
            "right-rev",
            "2026-01-01T00:00:00.000Z",
            "2026-01-01T00:00:00.000Z",
        );
        assert_eq!(stats.conflicts, 1);
        assert_eq!(merged, vec![asset("assets/a.png", "modified-hash")]);
    }

    /// An image reference survives when the side that deleted it loses to LWW,
    /// so its asset entry must survive too (spec §23.5). When the deletion
    /// wins, the entry goes.
    #[test]
    fn test_merge_revision_assets_follow_the_lww_winner() {
        let image = "![x](assets/a.png)\n";
        let base_assets = vec![asset("assets/a.png", "hash")];
        let base = format!("{image}{}", rewritten_doc(3000, 0, ""));
        let deleted = rewritten_doc(3000, 1500, "new");
        let kept = base.replace("line 2999\n", "last\n");
        for (deleted_ts, kept_ts, expected) in [
            (EARLIER, LATER, base_assets.clone()),
            (LATER, EARLIER, vec![]),
        ] {
            let (merged, stats) = three_way_merge_with_auto_resolve(
                &base, &deleted, &kept, "aaa", "bbb", deleted_ts, kept_ts, true,
            );
            assert_eq!(stats.lww, 1);
            let (assets, asset_stats) = merge_revision_assets(
                &merged,
                &base_assets,
                &[],
                &base_assets,
                "aaa",
                "bbb",
                deleted_ts,
                kept_ts,
            );
            assert_eq!(assets, expected);
            assert_eq!(asset_stats.conflicts, 0);
        }
    }

    /// Under the cap and with no LWW: one side deletes the only image
    /// reference, the other adds a second one. Both edits apply, the merged
    /// text still references the image, so its entry stays (spec §23.5).
    #[test]
    fn test_merge_revision_assets_keep_entry_for_second_reference() {
        let base_assets = vec![asset("assets/a.png", "hash")];
        let base = "![x](assets/a.png)\none\ntwo\nthree\n";
        let deleted = "one\ntwo\nthree\n";
        let added = "![x](assets/a.png)\none\ntwo\nthree\n![y](assets/a.png)\n";
        let none: &[crate::objects::AssetEntry] = &[];
        for (left, right, left_assets, right_assets) in [
            (deleted, added, none, &base_assets[..]),
            (added, deleted, &base_assets[..], none),
        ] {
            let (merged, stats) = three_way_merge_with_auto_resolve(
                base, left, right, "aaa", "bbb", EARLIER, LATER, true,
            );
            assert_eq!(merged, "one\ntwo\nthree\n![y](assets/a.png)\n");
            assert_eq!(stats, AutoResolveStats::default());
            let (assets, asset_stats) = merge_revision_assets(
                &merged,
                &base_assets,
                left_assets,
                right_assets,
                "aaa",
                "bbb",
                EARLIER,
                LATER,
            );
            assert_eq!(assets, base_assets);
            assert_eq!(asset_stats.conflicts, 0);
        }
    }

    /// One side removed the reference and the entry, the other changed the file:
    /// a conflict in the lists. The merged text has no reference, so there is
    /// nothing to report, or the count wouldn't match what `verso show` displays.
    #[test]
    fn test_merge_revision_assets_excludes_conflict_dropped_by_the_text() {
        let base = [asset("assets/a.png", "old")];
        let changed = [asset("assets/a.png", "new")];
        let text = "# Doc\n\nno reference here\n";
        let (assets, stats) =
            merge_revision_assets(text, &base, &[], &changed, "aaa", "bbb", EARLIER, EARLIER);
        assert_eq!(assets, []);
        assert_eq!(stats, AssetMergeStats::default());
    }

    /// Old entries, whose path no reference has any more, go; new ones stay,
    /// however the image is written and whatever directory it is in.
    #[test]
    fn test_merge_revision_assets_finds_every_reference_form() {
        let entries = [
            "assets/a b.png",
            "assets/a%20b.png",
            "media/b.png",
            "x/c.png",
        ];
        let entries = entries.map(|path| asset(path, "hash"));
        let text = "![a](assets/a%20b.png \"T\") ![b]\n\n`![c](x/c.png)`\n\n[b]: <media/b.png>\n";
        for (left, right) in [(&entries[..], &[][..]), (&[][..], &entries[..])] {
            let (assets, _) =
                merge_revision_assets(text, &[], left, right, "aaa", "bbb", EARLIER, LATER);
            assert_eq!(assets, [entries[0].clone(), entries[2].clone()]);
        }
    }

    /// Whichever side has the paths as an old version recorded them.
    #[test]
    fn test_merge_revision_assets_with_old_dot_segments() {
        let old = [
            asset("assets/./a.png", "a1"),
            asset("assets/./b.png", "b1"),
            asset("assets/./c%20.png", "c1"),
        ];
        let new = [
            asset("assets/a.png", "a2"),
            asset("assets/b.png", "b1"),
            asset("assets/c%20.png", "c1"),
        ];
        let text = "![](assets/./a.png) ![](./assets/b.png) ![](assets/c%2520.png)\n";
        let merge = |left: &[_], right: &[_]| {
            let (assets, stats) = merge_revision_assets(
                text,
                &old,
                left,
                right,
                "l",
                "r",
                "2025-01-01T00:00:00.000Z",
                "2025-01-02T00:00:00.000Z",
            );
            assert_eq!(stats.conflicts, 0);
            assets
        };
        assert_eq!(merge(&old, &new), new);
        assert_eq!(merge(&new, &old), new);
        assert_eq!(merge(&old, &old), crate::assets::without_dot_segments(&old));
    }

    /// The text is read once, not once per asset or directory.
    #[test]
    fn test_merge_revision_assets_with_many_assets() {
        let base_assets: Vec<_> = (0..20_000)
            .map(|i| asset(&format!("assets/{i}/a.png"), "hash"))
            .collect();
        let mut sorted = base_assets.clone();
        sorted.sort_by(|a, b| a.path.cmp(&b.path));
        let text: String = (0..20_000)
            .map(|i| format!("![x](assets/{i}/a.png)\n"))
            .collect();
        for (text, expected) in [
            (&text[..], sorted),
            ("![x](assets/17/a.png)\n", vec![base_assets[17].clone()]),
        ] {
            let started = std::time::Instant::now();
            let (assets, stats) = merge_revision_assets(
                text,
                &base_assets,
                &[],
                &base_assets,
                "aaa",
                "bbb",
                EARLIER,
                LATER,
            );
            assert_eq!(assets, expected);
            assert_eq!(stats.conflicts, 0);
            // Far more than it takes, and far less than a scan per asset would.
            assert!(started.elapsed().as_secs() < 20);
        }
    }
}
