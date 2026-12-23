//! Targeted edits: apply `{anchor, replacement}` pairs to the current HEAD
//! content without overwriting the whole document.
//!
//! Each edit has the same shape a suggestion carries, so applying a batch is
//! effectively "accept these suggestions immediately". The edits are resolved
//! against whatever HEAD is now, not the revision the client loaded, so two
//! clients editing different spans from the same stale view don't revert each
//! other.

use crate::objects::Anchor;
use serde::{Deserialize, Serialize};
use similar::{capture_diff_slices, Algorithm, DiffOp, DiffTag};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

/// A single targeted edit: replace the text identified by `anchor` with
/// `replacement`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edit {
    pub anchor: Anchor,
    pub replacement: String,
}

/// What happened to one edit in a batch passed to [`apply_edits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditOutcome {
    /// Applied at the given **byte** range of the HEAD content.
    Applied { start: usize, end: usize },
    /// `anchor.exact` is empty, or no occurrence of it in HEAD has matching context.
    NotFound,
    /// The edit resolved to a span that overlaps another edit's span in the
    /// same batch. Every edit involved in an overlap is rejected.
    Overlap,
}

impl EditOutcome {
    pub fn is_applied(&self) -> bool {
        matches!(self, EditOutcome::Applied { .. })
    }
}

/// Largest batch [`apply_edits`] callers should accept. Each edit costs a scan
/// of the document, so the HTTP handlers reject larger batches up front.
pub const MAX_EDITS: usize = 100;

/// Why an edit in a batch was not applied, as reported to HTTP clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    /// See [`EditOutcome::NotFound`]. Re-reading the document and rebuilding
    /// the anchor may help.
    NotFound,
    /// See [`EditOutcome::Overlap`]. Retrying the same batch fails the same
    /// way; the edits have to be merged or sent separately.
    Overlap,
}

/// One rejected edit: its index in the request and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Rejection {
    pub index: usize,
    pub reason: RejectReason,
}

/// The edits in `outcomes` that were not applied, in input order.
pub fn rejections(outcomes: &[EditOutcome]) -> Vec<Rejection> {
    outcomes
        .iter()
        .enumerate()
        .filter_map(|(index, o)| {
            let reason = match o {
                EditOutcome::Applied { .. } => return None,
                EditOutcome::NotFound => RejectReason::NotFound,
                EditOutcome::Overlap => RejectReason::Overlap,
            };
            Some(Rejection { index, reason })
        })
        .collect()
}

/// Resolve every edit against `head_content` and splice the ones that resolve.
///
/// `base_content` is the content the client computed its anchors against
/// (normally the `base_rev` revision), if known. It is used only as evidence
/// of which occurrences existed when the client looked; see steps 2 and 3.
///
/// Returns the new content (not canonicalized) and one outcome per edit, in
/// input order. If nothing applied, the returned content equals `head_content`.
///
/// Resolution for each edit:
/// 1. **Fast path:** if `base_rev` and `anchor.rev` are both `head_rev`, the
///    text at USV `anchor.start..anchor.end` equals `anchor.exact`, and the
///    text around it matches `prefix`/`suffix`, use that span without
///    scanning. Context is checked even here: with a one-character `exact`
///    such as the space in `[ ]`, offsets alone would match almost anywhere.
/// 2. Otherwise, consider every occurrence of `anchor.exact` in HEAD whose
///    surrounding text matches the anchor's full `prefix`/`suffix`, and pick
///    the one nearest `anchor.start` (ties go to the earlier occurrence). If
///    `base_content` had more such occurrences than HEAD has, one was
///    deleted and the nearest survivor may be the wrong one, so the edit is
///    rejected instead.
/// 3. If none match the full context, fall back to occurrences whose context
///    matches on the anchor's own line (the part of `prefix` after its last
///    newline and of `suffix` up to its first newline). This lets an edit
///    land after a neighbouring line changed, e.g. when two people tick
///    adjacent checklist items from the same stale view, or after the line
///    above was deleted (the bounding newline also matches the start or end
///    of the document). Line context alone can't tell identical lines apart,
///    so this tier only applies when exactly one occurrence in HEAD matches
///    and exactly one did in `base_content`. Without `base_content` it never
///    applies.
/// 4. Otherwise the edit is rejected as [`EditOutcome::NotFound`].
pub fn apply_edits(
    head_content: &str,
    head_rev: &str,
    base_rev: &str,
    base_content: Option<&str>,
    edits: &[Edit],
) -> (String, Vec<EditOutcome>) {
    apply_resolved(head_content, edits, |anchor| {
        let offsets = if base_rev == head_rev && anchor.rev == head_rev {
            Offsets::Exact
        } else {
            Offsets::Nearest
        };
        resolve(head_content, anchor, offsets, base_content)
    })
}

/// [`apply_edits`] for text known to have changed from `base_content` without
/// a new revision, such as a file edited while the edits were being saved.
///
/// Anchor offsets are not used at all: text inserted above a run of identical
/// lines leaves as many matches as before but shifts them all, so the nearest
/// one can be a neighbour of the line the client meant. Nor is the full
/// context proof: delete the first line of the run and the next one inherits
/// it. So an anchor is rejected as [`EditOutcome::NotFound`] unless its own
/// line of context is unique, both in `content` and in `base_content`.
pub fn apply_edits_to_changed_text(
    content: &str,
    base_content: Option<&str>,
    edits: &[Edit],
) -> (String, Vec<EditOutcome>) {
    apply_resolved(content, edits, |anchor| {
        resolve(content, anchor, Offsets::Ignored, base_content)
    })
}

/// Splice every edit that `resolve` finds a byte span of `head_content` for.
fn apply_resolved(
    head_content: &str,
    edits: &[Edit],
    resolve: impl Fn(&Anchor) -> Option<(usize, usize)>,
) -> (String, Vec<EditOutcome>) {
    let mut outcomes: Vec<EditOutcome> = edits
        .iter()
        .map(|e| match resolve(&e.anchor) {
            Some((start, end)) => EditOutcome::Applied { start, end },
            None => EditOutcome::NotFound,
        })
        .collect();

    // Reject every edit whose span overlaps another's. Spans are non-empty
    // (empty `exact` never resolves), so touching spans don't overlap.
    // Sorted by start, a span overlaps some other span iff it overlaps one
    // that starts earlier (tracked as the furthest end seen so far) or the
    // next one.
    let mut spans: Vec<(usize, usize, usize)> = outcomes
        .iter()
        .enumerate()
        .filter_map(|(i, o)| match *o {
            EditOutcome::Applied { start, end } => Some((start, end, i)),
            _ => None,
        })
        .collect();
    spans.sort_unstable();
    let mut overlapping = vec![false; spans.len()];
    let mut max_end = 0;
    for k in 0..spans.len() {
        let (start, end, _) = spans[k];
        if k > 0 && start < max_end {
            overlapping[k] = true;
        }
        if spans.get(k + 1).is_some_and(|&(next, _, _)| next < end) {
            overlapping[k] = true;
        }
        max_end = max_end.max(end);
    }
    for (k, &(_, _, i)) in spans.iter().enumerate() {
        if overlapping[k] {
            outcomes[i] = EditOutcome::Overlap;
        }
    }

    let mut content = String::with_capacity(head_content.len());
    let mut copied = 0;
    for (k, &(start, end, i)) in spans.iter().enumerate() {
        if overlapping[k] {
            continue;
        }
        content.push_str(&head_content[copied..start]);
        content.push_str(&edits[i].replacement);
        copied = end;
    }
    content.push_str(&head_content[copied..]);

    (content, outcomes)
}

/// The context an anchor must match, at full and same-line granularity.
struct Context<'a> {
    exact: &'a str,
    prefix: &'a str,
    suffix: &'a str,
    line_prefix: &'a str,
    line_suffix: &'a str,
}

impl<'a> Context<'a> {
    fn new(anchor: &'a Anchor) -> Self {
        let line_prefix = match anchor.prefix.rfind('\n') {
            Some(nl) => &anchor.prefix[nl..],
            None => anchor.prefix.as_str(),
        };
        let line_suffix = match anchor.suffix.find('\n') {
            Some(nl) => &anchor.suffix[..=nl],
            None => anchor.suffix.as_str(),
        };
        Context {
            exact: &anchor.exact,
            prefix: &anchor.prefix,
            suffix: &anchor.suffix,
            line_prefix,
            line_suffix,
        }
    }

    /// Whether the text around an occurrence of `exact` at byte `start`
    /// matches the full `prefix`/`suffix`.
    fn full(&self, content: &str, start: usize) -> bool {
        content[..start].ends_with(self.prefix)
            && content[start + self.exact.len()..].starts_with(self.suffix)
    }

    /// Whether the text around an occurrence matches the anchor's own line of
    /// context. The newline bounding the line context also matches the start
    /// or end of the document, so a line that became the first or last one
    /// still counts. Implied by [`Context::full`].
    fn line(&self, content: &str, start: usize) -> bool {
        let before = &content[..start];
        let after = &content[start + self.exact.len()..];
        let prefix_ok = before.ends_with(self.line_prefix)
            || self.line_prefix.strip_prefix('\n') == Some(before);
        let suffix_ok = after.starts_with(self.line_suffix)
            || self.line_suffix.strip_suffix('\n') == Some(after);
        prefix_ok && suffix_ok
    }
}

/// Every occurrence of non-empty `needle` in `content`, in document order, as
/// `(byte_start, usv_start)`. Occurrences may overlap (e.g. "aa" in "aaa").
/// None if `needle` is empty.
///
/// A full pass is linear, also for a long `needle` that repeats itself, such as
/// one half of a long run of dashes: two occurrences are never closer than the
/// needle's period, and one that is just that far on only needs its end compared.
pub fn occurrences<'a>(
    content: &'a str,
    needle: impl AsRef<str> + 'a,
) -> impl Iterator<Item = (usize, usize)> + 'a {
    let mut last = None;
    let mut period = None;
    let mut usv = 0;
    let mut usv_at = 0;
    std::iter::from_fn(move || {
        let needle = needle.as_ref();
        if needle.is_empty() {
            return None;
        }
        let start = match last {
            None => content.find(needle)?,
            Some(last) => {
                let period = *period.get_or_insert_with(|| smallest_period(needle.as_bytes()));
                let next = last + period;
                let rest = &content.as_bytes()[last + needle.len()..];
                if rest.starts_with(&needle.as_bytes()[needle.len() - period..]) {
                    next
                } else {
                    next + content[next..].find(needle)?
                }
            }
        };
        usv += content[usv_at..start].chars().count();
        usv_at = start;
        last = Some(start);
        Some((start, usv))
    })
}

/// The smallest `p > 0` for which `text[p..]` is a prefix of the non-empty `text`:
/// its length, if it doesn't repeat itself. For UTF-8, that is at a character
/// boundary, as the text's first byte is there again.
fn smallest_period(text: &[u8]) -> usize {
    // For each prefix, the length of its longest proper prefix that also ends it.
    let mut borders = vec![0; text.len()];
    let mut border = 0;
    for i in 1..text.len() {
        while border > 0 && text[i] != text[border] {
            border = borders[border - 1];
        }
        border += usize::from(text[i] == text[border]);
        borders[i] = border;
    }
    text.len() - border
}

/// What an anchor's offsets say about the text it is resolved in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Offsets {
    /// They were computed on it: use them if the text there matches.
    Exact,
    /// They are roughly right: pick the match nearest to them.
    Nearest,
    /// They can't tell matches apart: the anchor's line must be unique.
    Ignored,
}

/// Resolve one anchor to a byte span of `content`, per [`apply_edits`].
fn resolve(
    content: &str,
    anchor: &Anchor,
    offsets: Offsets,
    base_content: Option<&str>,
) -> Option<(usize, usize)> {
    let exact = anchor.exact.as_str();
    if exact.is_empty() {
        return None;
    }
    let ctx = Context::new(anchor);

    if offsets == Offsets::Exact {
        if let Some((start, end)) = usv_range_to_bytes(content, anchor.start, anchor.end) {
            if &content[start..end] == exact && ctx.full(content, start) {
                return Some((start, end));
            }
        }
    }

    // How many occurrences in the client's base view match the full and the
    // line context. A full-context match is also a line match, so these
    // count the anchor itself when the base content is what the client saw.
    let (base_full, base_line) = match base_content {
        Some(base) => occurrences(base, exact).fold((0, 0), |(full, line), (start, _)| {
            if ctx.full(base, start) {
                (full + 1, line + 1)
            } else if ctx.line(base, start) {
                (full, line + 1)
            } else {
                (full, line)
            }
        }),
        None => (0, 0),
    };
    // If the base had several full-context matches, HEAD must still have as
    // many: with fewer, one was deleted, and the nearest survivor may not be
    // the one the client meant.
    let need_full_count = base_full >= 2;

    if offsets == Offsets::Ignored {
        let mut matches = occurrences(content, exact)
            .map(|(start, _)| start)
            .filter(|&start| ctx.line(content, start));
        let start = matches.next()?;
        let unique = base_line <= 1 && matches.next().is_none();
        // As below, line context alone counts only if the base had it too.
        let known = base_line == 1 || ctx.full(content, start);
        return (unique && known).then_some((start, start + exact.len()));
    }

    // One pass over HEAD: track the nearest full-context match (as
    // (distance, byte_start)) and, until one is found, the line-context
    // matches.
    let mut best_full: Option<(usize, usize)> = None;
    let mut full_count = 0;
    let mut line_match: Option<usize> = None;
    let mut line_ambiguous = false;
    for (start, usv) in occurrences(content, exact) {
        let dist = usv.abs_diff(anchor.start);
        if let Some((best_dist, _)) = best_full {
            // Occurrences come in document order, so once past the anchor's
            // offset, every later one is farther away.
            if !need_full_count && usv >= anchor.start && dist >= best_dist {
                break;
            }
        }
        if ctx.full(content, start) {
            full_count += 1;
            // Strictly nearer only, so ties keep the earlier occurrence.
            if best_full.is_none_or(|(best_dist, _)| dist < best_dist) {
                best_full = Some((dist, start));
            }
        } else if best_full.is_none() && !line_ambiguous && ctx.line(content, start) {
            line_ambiguous = line_match.is_some();
            line_match = Some(start);
        }
    }

    let start = match (best_full, line_match) {
        (Some(_), _) if need_full_count && full_count < base_full => return None,
        (Some((_, start)), _) => start,
        // Line context alone can't tell identical lines apart, so the match
        // must be the only one in HEAD, and the anchor's line must have been
        // unique in the base too: otherwise a deleted duplicate would leave
        // its twin as the sole, wrong, candidate.
        (None, Some(start)) if !line_ambiguous && base_line == 1 => start,
        _ => return None,
    };
    Some((start, start + exact.len()))
}

/// Convert a USV range to a byte range of `content`, or `None` if it is out of
/// bounds or inverted.
pub fn usv_range_to_bytes(content: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    if start > end {
        return None;
    }
    let mut boundaries = content
        .char_indices()
        .map(|(b, _)| b)
        .chain(std::iter::once(content.len()));
    let start_byte = boundaries.nth(start)?;
    let end_byte = if end == start {
        start_byte
    } else {
        boundaries.nth(end - start - 1)?
    };
    Some((start_byte, end_byte))
}

/// The **byte** range that accepting a suggestion replaces, given the anchor's
/// byte range `start..end` in `content` and its `replacement`.
///
/// A deletion (empty `replacement`) that leaves its line empty or
/// whitespace-only widens to the whole line, newline included (`\n` or
/// `\r\n`), so the document doesn't keep a blank line. Deleting a middle list
/// item then gives `- a\n- c`, not the loose list `- a\n\n- c`. A
/// partial-line deletion, or any non-empty replacement, keeps `start..end`
/// so the rest of its line doesn't merge with the next one. So does a
/// deletion of only whitespace: removing the spaces on a blank line between
/// two paragraphs must not remove the line and join the paragraphs.
///
/// The span may end at the anchor's own line break (it took the newline), or
/// at the end of `content`. The returned offsets stay on UTF-8 boundaries when
/// `start` and `end` do, as the widening only crosses ASCII spaces, tabs,
/// `\r` and `\n`.
///
/// Every accept path (`verso suggest apply`, `verso serve`, the hosted
/// server) uses this, so they can't drift apart. The UI's "After accepting"
/// preview applies a similar rule to deleted list items.
pub fn accept_span(content: &str, start: usize, end: usize, replacement: &str) -> (usize, usize) {
    // Deleting only whitespace (e.g. the spaces on a blank separator line)
    // must not take the line with it, or two paragraphs would merge.
    if !replacement.is_empty()
        || content[start..end]
            .trim_matches([' ', '\t', '\r', '\n'])
            .is_empty()
    {
        return (start, end);
    }
    let is_blank = |s: &str| s.bytes().all(|b| b == b' ' || b == b'\t');
    let line_start = content[..start].rfind('\n').map_or(0, |i| i + 1);
    if !is_blank(&content[line_start..start]) {
        return (start, end);
    }
    // The anchor took its line break: the rest of the line is already gone.
    if content[..end].ends_with('\n') {
        return (line_start, end);
    }
    let rest = &content[end..];
    let line_end = rest.find('\n').map_or(rest.len(), |i| i + 1);
    let tail = rest[..line_end]
        .strip_suffix('\n')
        .map(|t| t.strip_suffix('\r').unwrap_or(t))
        .unwrap_or(&rest[..line_end]);
    if is_blank(tail) {
        (line_start, end + line_end)
    } else {
        (start, end)
    }
}

/// Where the text at the non-empty byte range `span` of `old` is in `new`, an
/// edited version of it. The text may differ in whitespace there, but the range
/// isn't empty.
///
/// `None` if the text was changed or removed, or if it isn't clear that it is the
/// same text. On a line that changed, a word next to it must have been kept too,
/// unless it is alone in its paragraph or at least four words long. And what is
/// kept before or after it must not have been joined to it by removing what was
/// between, or come from another line that changed, as when `A costs 10` and
/// `B costs 20` become `A costs 20`. Nor may any two parts of its line have been
/// joined that way, even if they aren't next to it. If other words took the place of what
/// was removed, that counts as rewording it, not as joining the parts.
///
/// Also `None` for text that moved past other text, and for large documents that
/// were mostly rewritten, as comparing those takes long.
pub fn moved_span(old: &str, new: &str, span: Range<usize>) -> Option<Range<usize>> {
    LineEdits::new(old, new).moved_span(span)
}

/// How the lines of `old` were edited into those of `new`, for finding several
/// spans with [`moved_span`]: comparing the texts is the slow part.
pub(crate) struct LineEdits<'a> {
    old: &'a str,
    new: &'a str,
    old_lines: Vec<&'a str>,
    old_starts: Vec<usize>,
    new_starts: Vec<usize>,
    /// `None` if comparing them takes too long.
    ops: Option<Vec<DiffOp>>,
}

impl<'a> LineEdits<'a> {
    pub(crate) fn new(old: &'a str, new: &'a str) -> Self {
        const MAX_STEPS: usize = 200_000_000;
        let (old_lines, old_starts) = lines_with_starts(old);
        let (new_lines, new_starts) = lines_with_starts(new);
        let ops = bounded_diff(&old_lines, &new_lines, MAX_STEPS);
        LineEdits {
            old,
            new,
            old_lines,
            old_starts,
            new_starts,
            ops,
        }
    }

    pub(crate) fn moved_span(&self, span: Range<usize>) -> Option<Range<usize>> {
        // Whitespace at the end of a line can be gone though the line counts as the same.
        self.find_moved(span).filter(|at| !at.is_empty())
    }

    fn find_moved(&self, span: Range<usize>) -> Option<Range<usize>> {
        let LineEdits {
            old,
            new,
            old_lines,
            old_starts,
            new_starts,
            ops,
        } = self;
        let ops = ops.as_ref()?;
        let line_of = |at: usize| old_starts.partition_point(|&start| start <= at) - 1;
        let (first, last) = (line_of(span.start), line_of(span.end - 1));
        // Where each operation starts in `new`. A deletion can give it wrong.
        let new_at: Vec<usize> = ops
            .iter()
            .scan(0, |at, op| {
                let start = *at;
                *at += op.new_range().len();
                Some(start)
            })
            .collect();
        // Insertions aren't in any line, and can be out of order.
        let touches = |op: &DiffOp| {
            let lines = op.old_range();
            !lines.is_empty() && lines.start <= last && lines.end > first
        };
        let i = ops.iter().position(touches)?;
        let j = ops.iter().rposition(touches)?;
        let (from, to) = (&ops[i], &ops[j]);
        if i == j && from.tag() == DiffTag::Equal {
            let shifted = |line: usize, at: usize| {
                let line_now = new_at[i] + (line - from.old_range().start);
                let into = at - old_starts[line];
                let was = &old[old_starts[line]..old_starts[line + 1]];
                let now = &new[new_starts[line_now]..new_starts[line_now + 1]];
                // They can differ in the whitespace at their ends.
                let text = |line: &str| line.trim_end_matches(['\r', '\n']).len();
                new_starts[line_now]
                    + if into > text(was) && into == was.len() {
                        now.len()
                    } else if into >= text(was) && into > old_lines[line].len() {
                        // After the spaces at the end of the line.
                        text(now)
                    } else if was[..text(was)] == now[..text(now)] {
                        into.min(text(was))
                    } else {
                        into.min(old_lines[line].len())
                    }
            };
            return Some(shifted(first, span.start)..shifted(last, span.end));
        }

        // Look closer at the lines that changed.
        let old_from = old_starts[from.old_range().start];
        let new_from = new_starts[new_at[i]];
        let old_tokens = tokens(&old[old_from..old_starts[to.old_range().end]]);
        let new_tokens = tokens(&new[new_from..new_starts[new_at[j] + to.new_range().len()]]);
        const MAX_TOKEN_STEPS: usize = 20_000_000;
        let mut kept = vec![None; old_tokens.len()];
        let key = |tokens: &[Token<'_>]| -> Vec<String> {
            let key = |t: &Token| if t.is_space() { " " } else { t.text }.to_string();
            tokens.iter().map(key).collect()
        };
        for op in bounded_diff(&key(&old_tokens), &key(&new_tokens), MAX_TOKEN_STEPS)? {
            if op.tag() == DiffTag::Equal {
                for (o, n) in op.old_range().zip(op.new_range()) {
                    kept[o] = Some(n);
                }
            }
        }

        let (start, end) = (span.start - old_from, span.end - old_from);
        let token_of = |at: usize| old_tokens.partition_point(|t| t.start <= at) - 1;
        let (a, b) = (token_of(start), token_of(end - 1));
        let c = kept[a]?;
        let d = c + (b - a);
        if (a..=b).any(|i| kept[i] != Some(c + (i - a))) {
            return None;
        }

        let mut origin = vec![None; new_tokens.len()];
        for (o, n) in kept.iter().enumerate() {
            if let Some(n) = *n {
                origin[n] = Some(o);
            }
        }
        // How many words before each token were removed.
        let mut removed = vec![0];
        for (token, kept) in old_tokens.iter().zip(&kept) {
            let is_removed = token.is_word() && kept.is_none();
            removed.push(removed[removed.len() - 1] + usize::from(is_removed));
        }
        let removed_between =
            |from: usize, to: usize| from + 1 < to && removed[to] > removed[from + 1];

        // The nearest words in the paragraph, in each version.
        let before = nearest_word(&old_tokens, (0..a).rev());
        let after = nearest_word(&old_tokens, b + 1..old_tokens.len());
        let new_before = nearest_word(&new_tokens, (0..c).rev());
        let new_after = nearest_word(&new_tokens, d + 1..new_tokens.len());

        let mut same_sides = 0;
        let mut kept_words = 0;
        for (old_word, new_word) in [(before, new_before), (after, new_after)] {
            let from = new_word.and_then(|n| origin[n]);
            if from == old_word && from.is_some() == new_word.is_some() {
                same_sides += 1;
                kept_words += usize::from(old_word.is_some());
            } else if let Some(o) = from {
                if removed_between(o.min(b), o.max(a)) {
                    return None;
                }
            }
        }
        // A word that is new on the line, but was on another one that changed, may have
        // come from there with the text. If so, that isn't the text that was here. It
        // is fine if only line breaks changed between the two.
        let elsewhere: HashSet<&str> = ops
            .iter()
            .filter(|op| op.tag() != DiffTag::Equal)
            .flat_map(|op| op.old_range())
            .filter(|line| !(first..=last).contains(line))
            .flat_map(|line| tokens(old_lines[line]))
            .filter(Token::is_word)
            .map(|token| token.text)
            .collect();
        let here: HashSet<&str> = old_lines[first..=last]
            .iter()
            .flat_map(|line| tokens(line))
            .map(|token| token.text)
            .collect();
        let line_before = (0..c).rev().take_while(|n| !new_tokens[*n].breaks_line());
        let line_after = (d + 1..new_tokens.len()).take_while(|n| !new_tokens[*n].breaks_line());
        for n in line_before.clone().chain(line_after.clone()) {
            let text = new_tokens[n].text;
            let rewrapped = origin[n].is_some_and(|o| !removed_between(o.min(b), o.max(a)));
            if !rewrapped && !here.contains(text) && elsewhere.contains(text) {
                return None;
            }
        }
        // Two parts of the line that were joined can be from different sentences, and
        // the text from the one that was removed.
        let line_start = line_before.clone().last().unwrap_or(c);
        let line_end = line_after.clone().last().unwrap_or(d);
        let mut previous = None;
        for n in (line_start..=line_end).filter(|n| new_tokens[*n].is_word()) {
            if let (Some(from), Some(to)) = (previous, origin[n]) {
                if removed_between(from, to) {
                    return None;
                }
            }
            previous = origin[n];
        }
        let words = old_tokens[a..=b].iter().filter(|t| t.is_word()).count();
        if kept_words == 0 && same_sides < 2 && words < 4 {
            return None;
        }

        // An offset within a token only means the same if the token is the same,
        // which one of whitespace may not be.
        let offset = |o: usize, n: usize, at: usize| {
            let (o, n) = (&old_tokens[o], &new_tokens[n]);
            let into = at - o.start;
            if into == 0 || o.text == n.text {
                Some(new_from + n.start + into)
            } else {
                (into == o.text.len()).then_some(new_from + n.start + n.text.len())
            }
        };
        Some(offset(a, c, start)?..offset(b, d, end)?)
    }
}

/// The difference between two lists, or `None` if finding it takes more than
/// about `max_steps`. That is their length times the number of changes, where
/// moving an item counts as two.
fn bounded_diff<T: Eq + std::hash::Hash>(
    old: &[T],
    new: &[T],
    max_steps: usize,
) -> Option<Vec<DiffOp>> {
    // Numbers are faster to compare.
    let mut numbers: HashMap<&T, usize> = HashMap::new();
    let mut number = |item| {
        let next = numbers.len();
        *numbers.entry(item).or_insert(next)
    };
    let old: Vec<usize> = old.iter().map(&mut number).collect();
    let new: Vec<usize> = new.iter().map(&mut number).collect();
    let max_changes = max_steps / (old.len() + new.len()).max(1);
    if crate::merge::edit_distance_exceeds(&old, &new, max_changes) {
        return None;
    }
    Some(capture_diff_slices(Algorithm::Myers, &old, &new))
}

/// The lines of `text` without whitespace at their ends, and the byte offset of
/// each line, followed by the length of `text`.
fn lines_with_starts(text: &str) -> (Vec<&str>, Vec<usize>) {
    let mut starts = vec![0];
    let mut lines = Vec::new();
    for line in text.split_inclusive('\n') {
        starts.push(starts[lines.len()] + line.len());
        lines.push(line.trim_end());
    }
    (lines, starts)
}

/// A word, a run of whitespace, or any other character. In scripts written
/// without spaces, such as Chinese, each character is a word, but digits of any
/// kind form one number.
struct Token<'a> {
    start: usize,
    text: &'a str,
}

impl Token<'_> {
    fn is_space(&self) -> bool {
        self.text.starts_with(char::is_whitespace)
    }

    fn is_word(&self) -> bool {
        self.text.starts_with(char::is_alphanumeric)
    }

    fn breaks_line(&self) -> bool {
        self.text.contains('\n')
    }

    fn breaks_paragraph(&self) -> bool {
        self.text.matches('\n').count() > 1
    }
}

/// Whether `c` is of a script that has spaces between words: it is before the
/// CJK blocks, or a fullwidth digit or Latin letter. Spec Section 14.7 defines word
/// characters by this.
pub(crate) fn is_spaced(c: char) -> bool {
    c < '\u{2E80}' || matches!(c, '０'..='９' | 'Ａ'..='Ｚ' | 'ａ'..='ｚ')
}

fn tokens(text: &str) -> Vec<Token<'_>> {
    let mut out: Vec<Token> = Vec::new();
    let is_joined = |c: char| is_spaced(c) || c.is_numeric();
    for (at, c) in text.char_indices() {
        let end = at + c.len_utf8();
        match out.last_mut() {
            Some(last)
                if (last.is_word()
                    && c.is_alphanumeric()
                    && is_joined(c)
                    && last.text.starts_with(is_joined))
                    || (last.is_space() && c.is_whitespace()) =>
            {
                last.text = &text[last.start..end];
            }
            _ => out.push(Token {
                start: at,
                text: &text[at..end],
            }),
        }
    }
    out
}

/// The first word among `tokens[order]`, up to the end of the paragraph.
fn nearest_word(tokens: &[Token], order: impl Iterator<Item = usize>) -> Option<usize> {
    for i in order {
        if tokens[i].breaks_paragraph() {
            return None;
        }
        if tokens[i].is_word() {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occurrences_finds_what_trying_every_position_does() {
        let texts = [
            "aaaaaaa",
            "abaababaabaab",
            "aabaaabaaaabaa",
            "éaéaééaéa",
            "abcabcab",
        ];
        for content in texts {
            let bounds: Vec<usize> = content.char_indices().map(|(at, _)| at).collect();
            for needle in texts.iter().flat_map(|text| {
                let ends: Vec<usize> = text.char_indices().map(|(at, _)| at).collect();
                ends.into_iter().skip(1).map(|end| &text[..end])
            }) {
                let tried: Vec<(usize, usize)> = bounds
                    .iter()
                    .enumerate()
                    .filter(|(_, &at)| content[at..].starts_with(needle))
                    .map(|(usv, &at)| (at, usv))
                    .collect();
                let found: Vec<_> = occurrences(content, needle).collect();
                assert_eq!(found, tried, "{needle} in {content}");
            }
        }
        assert_eq!(occurrences("ab", "").count(), 0);
    }

    /// Moved lines are as much work to compare as changed ones.
    #[test]
    fn moved_span_gives_up_on_a_large_document_that_was_reordered() {
        let paragraphs: Vec<String> = (0..12_000).map(|i| format!("Line {i}.\n\n")).collect();
        let old = paragraphs.concat();
        let first = 0.."Line 0.".len();
        let reversed: String = paragraphs.iter().rev().map(String::as_str).collect();
        assert_eq!(moved_span(&old, &reversed, first.clone()), None);
        let (a, b) = paragraphs.split_at(6_000);
        let swapped = [b, a].concat().concat();
        assert_eq!(moved_span(&old, &swapped, first.clone()), None);

        let edited = format!("New.\n\n{}", old.replace("Line 50", "Row 50"));
        assert_eq!(moved_span(&old, &edited, first), Some(6..13));
    }

    #[test]
    fn moved_span_follows_text_through_edits() {
        fn moved<'a>(old: &str, new: &'a str, text: &str) -> Option<(usize, &'a str)> {
            let start = old.find(text).unwrap();
            moved_span(old, new, start..start + text.len()).map(|r| (r.start, &new[r]))
        }
        // Trailing spaces and the line ending, which only differs.
        assert_eq!(
            moved("First.  \nx\n", "First.  \r\nx\r\n", "First.  "),
            Some((0, "First.  "))
        );
        assert_eq!(
            moved("First.\nx\n", "First.\r\nx\r\n", "First.\n"),
            Some((0, "First.\r\n"))
        );
        // Only the last line had no line ending.
        assert_eq!(moved("a", "a\n", "a"), Some((0, "a")));
        // Other spaces at the end of the line.
        assert_eq!(
            moved("Hello  \nx\n", "Hello\t  \nx\n", "Hello  "),
            Some((0, "Hello\t  "))
        );
        assert_eq!(
            moved("Hello  \nx\n", "Hello\t  \nx\n", "Hello"),
            Some((0, "Hello"))
        );
        // A number in fullwidth digits that got longer.
        assert_eq!(moved("Cost: $１２\n", "Cost: $１２３\n", "１２"), None);
        assert_eq!(
            moved("Cost: $１２ now\n", "Cost: $１２ then\n", "１２"),
            Some((7, "１２"))
        );
        // An unchanged line, shifted, and with other line endings.
        assert_eq!(moved("a\n\nb c\n", "x\ny\n\nb c\n", "c"), Some((7, "c")));
        assert_eq!(
            moved("a\nb\nc\n", "x\r\nb\r\nc\r\n", "b\nc"),
            Some((3, "b\r\nc"))
        );
        // Edits next to it, on either side.
        let old = "é Cost: 20 dollars.\n";
        assert_eq!(moved(old, "é Cost: 20 euros.\n", "20"), Some((9, "20")));
        assert_eq!(
            moved(old, "The price: 20 dollars.\n", "20"),
            Some((11, "20"))
        );
        // Rewrapped.
        assert_eq!(moved("a b c d\n", "a b\nc d e\n", "b c"), Some((2, "b\nc")));
        // Part of a word.
        assert_eq!(moved("a foxes b\n", "a foxes c\n", "ox"), Some((3, "ox")));
        // The whole line, while other lines change.
        assert_eq!(
            moved("- a\n- b\n- c\n", "- x\n- b\n- y\n", "b"),
            Some((6, "b"))
        );

        assert_eq!(
            moved("aa bb\ncc dd\nee\n", "aa bb cc\ndd ee\n", "cc dd"),
            Some((6, "cc\ndd"))
        );
        // Text added to all there was, if that is enough to recognize it.
        assert_eq!(
            moved("A b c d.\n", "A b c d. E.\n", "A b c d."),
            Some((0, "A b c d."))
        );
        // Without spaces between words.
        assert_eq!(
            moved("成本是二十美元\n", "总成本是二十美元\n", "二十"),
            Some((12, "二十"))
        );
        // Whitespace at the end of a line is gone.
        assert_eq!(moved("a\n", "a", "a\n"), Some((0, "a")));

        // What was between two lines, or two parts of one, was removed.
        for (old, new) in [
            (
                "A costs 10 euros.\n\nB costs 20 euros.\n",
                "A costs 20 euros.\n",
            ),
            (
                "- A costs 10 euros\n- B costs 20 euros\n",
                "- A costs 20 euros\n",
            ),
            (
                "A costs 10 euros.\n\nB costs 20 euros.\n\nC\n",
                "A costs 20 euros.\n\nC\n",
            ),
            ("- A 10\n- 20 euros\n", "- A 20\n"),
        ] {
            assert_eq!(moved(old, new, "20"), None, "{new}");
        }
        // It was removed, and what was next to it now has the same text.
        for (old, new, text) in [
            ("- A costs 40\n- B costs 20\n", "- B costs 40\n", "40"),
            (
                "A costs 10\n\nB costs 40\n\nC costs 30\n",
                "B costs 10\n\nC costs 30\n",
                "10",
            ),
        ] {
            assert_eq!(moved(old, new, text), None, "{new}");
        }
        // The diff has a deletion before what it says is the third line.
        let new = "\r\n\u{2028}bbaab二\n\n\n  -";
        assert_eq!(moved_span("ab\n\n é", new, 0..4), None);
        // An insertion in the second line comes after the third.
        let old = "b\u{2028}é二\r\nba.二\n\n";
        assert_eq!(moved_span(old, "\n\n二\r\n", 10..18), None);
        // Too much was rewritten to compare.
        let lines = |n: usize| {
            (0..9_000)
                .map(|i| format!("{}\n", i * 2 + n))
                .collect::<String>()
        };
        assert_eq!(
            moved(&(lines(0) + "x y\n"), &(lines(1) + "x z\n"), "x"),
            None
        );

        // It was changed or removed, and there is another one now.
        let old = "Total: 10 units.\n\nCost: 20 dollars.\n";
        assert_eq!(
            moved(old, "Total: 20 units.\n\nCost: 30 dollars.\n", "20"),
            None
        );
        assert_eq!(moved(old, "Total: 20 units.\n", "20"), None);
        assert_eq!(moved("Fox\n\nCat\n", "The Fox ran.\n\nCat\n", "Fox"), None);
        assert_eq!(moved("a foxes b\n", "a boxes b\n", "ox"), None);
        assert_eq!(moved("a\n", "", "a"), None);
    }

    /// Where `text` of `old` is in `new`.
    fn moved_to(old: &str, new: &str, text: &str) -> Option<usize> {
        let start = old.find(text).unwrap();
        moved_span(old, new, start..start + text.len()).map(|at| at.start)
    }

    #[test]
    fn moved_span_refuses_a_line_joined_from_two_parts() {
        for (old, new) in [
            ("A bills 10; B costs 20.\n", "A costs 20.\n"),
            ("20 costs B; 10 bills A.\n", "20 costs A.\n"),
            ("A bills 10; B costs 20.\n", "New: A costs 20 now.\n"),
        ] {
            assert_eq!(moved_to(old, new, "20"), None, "{new}");
        }
        // Nothing was joined: words were removed at the edge of the line, replaced,
        // added, or removed from another line.
        let old = "A bills 10; B costs 20.\n";
        assert_eq!(moved_to(old, "B costs 20.\n", "20"), Some(8));
        assert_eq!(moved_to(old, "A bills 15; B costs 20.\n", "20"), Some(20));
        assert_eq!(
            moved_to(old, "A bills 10; B now costs 20.\n", "20"),
            Some(24)
        );
        let old = "One two three\nB costs 20.\n";
        assert_eq!(
            moved_to(old, "One three\nB costs 20 now.\n", "20"),
            Some(18)
        );
    }

    #[test]
    fn moved_span_takes_digits_of_any_kind_as_one_number() {
        for (old, new, text) in [
            ("Cost: $𝟏𝟐\n", "Cost: $𝟏𝟐𝟑\n", "𝟏𝟐"),
            ("Cost: $𝟏𝟐 now\n", "Cost: $𝟑𝟏𝟐 now\n", "𝟏𝟐"),
        ] {
            assert_eq!(moved_to(old, new, text), None, "{new}");
        }
        let now = moved_to("Cost: $𝟏𝟐 now\n", "Cost: $𝟏𝟐 then\n", "𝟏𝟐");
        assert_eq!(now, Some(7));
    }

    #[test]
    fn moved_span_is_never_empty() {
        assert_eq!(moved_to("\t\n", "\n", "\t"), None);
        assert_eq!(moved_to("a\t\nb\n", "a\nb\n", "\t"), None);
    }

    #[test]
    fn accept_span_whole_line_deletion_takes_newline() {
        let c = "- a\n- b\n- c\n";
        assert_eq!(accept_span(c, 4, 7, ""), (4, 8));
        let c = "- a\r\n- b\r\n- c\r\n";
        assert_eq!(accept_span(c, 5, 8, ""), (5, 10));
    }

    #[test]
    fn accept_span_whitespace_only_remainder_takes_line() {
        // Leading indentation and trailing spaces left behind go with the line.
        let c = "a\n  b  \nc\n";
        assert_eq!(accept_span(c, 4, 5, ""), (2, 8));
    }

    #[test]
    fn accept_span_partial_line_deletion_keeps_newline() {
        let c = "a. tail\nb\n";
        assert_eq!(accept_span(c, 1, 7, ""), (1, 7));
        let c = "a. tail\r\nb\r\n";
        assert_eq!(accept_span(c, 1, 7, ""), (1, 7));
        // Starts the line but text follows on it.
        let c = "ab\nc\n";
        assert_eq!(accept_span(c, 0, 1, ""), (0, 1));
        // Multi-line from mid-line.
        let c = "a. x\ny\nz\n";
        assert_eq!(accept_span(c, 1, 6, ""), (1, 6));
    }

    #[test]
    fn accept_span_anchor_with_its_newline() {
        let c = "a\n  b\nc\n";
        assert_eq!(accept_span(c, 4, 6, ""), (2, 6));
    }

    #[test]
    fn accept_span_multibyte_and_multi_line() {
        // Non-ASCII text around the anchor keeps the offsets on char boundaries.
        let c = "é\nñ ü\nö\n";
        let (s, e) = accept_span(c, 3, 8, "");
        assert_eq!((s, e), (3, 9));
        assert_eq!(&c[..s], "é\n");
        assert_eq!(&c[e..], "ö\n");
        // A multi-line anchor covering whole lines takes the last line's newline.
        let c = "a\nb\nc\nd\n";
        assert_eq!(accept_span(c, 2, 5, ""), (2, 6));
    }

    #[test]
    fn accept_span_last_line_without_newline() {
        // The preceding newline stays: "a\nb" minus "b" is "a\n", which is
        // already canonical (one trailing newline), so don't take it too.
        let c = "a\nb";
        assert_eq!(accept_span(c, 2, 3, ""), (2, 3));
        let c = "b";
        assert_eq!(accept_span(c, 0, 1, ""), (0, 1));
    }

    #[test]
    fn accept_span_whitespace_only_deletion_keeps_line() {
        // Deleting the spaces on a blank separator line keeps the line, so the
        // paragraphs on either side don't merge.
        let c = "p1\n  \np2\n";
        assert_eq!(accept_span(c, 3, 5, ""), (3, 5));
        let c = "p1\n\t\r\np2\n";
        assert_eq!(accept_span(c, 3, 4, ""), (3, 4));
    }

    #[test]
    fn accept_span_replacement_or_empty_range_unchanged() {
        let c = "a\nb\nc\n";
        assert_eq!(accept_span(c, 2, 3, "x"), (2, 3));
        assert_eq!(accept_span(c, 2, 2, ""), (2, 2));
    }

    /// Build an edit whose anchor is `exact` at USV `start` in `content`, with
    /// up to 64 USVs of context, the way a client would capture it.
    fn edit_at(content: &str, rev: &str, start: usize, exact: &str, replacement: &str) -> Edit {
        let chars: Vec<char> = content.chars().collect();
        let end = start + exact.chars().count();
        assert_eq!(chars[start..end].iter().collect::<String>(), exact);
        Edit {
            anchor: Anchor {
                rev: rev.to_string(),
                start,
                end,
                exact: exact.to_string(),
                prefix: chars[start.saturating_sub(64)..start].iter().collect(),
                suffix: chars[end..(end + 64).min(chars.len())].iter().collect(),
            },
            replacement: replacement.to_string(),
        }
    }

    fn usv_of(content: &str, needle: &str) -> usize {
        content[..content.find(needle).unwrap()].chars().count()
    }

    #[test]
    fn fast_path_applies_at_offsets() {
        let head = "- [ ] socks\n- [ ] shoes\n";
        let e = edit_at(head, "r1", usv_of(head, " ] shoes"), " ", "x");
        let (out, outcomes) = apply_edits(head, "r1", "r1", Some(head), &[e]);
        assert_eq!(out, "- [ ] socks\n- [x] shoes\n");
        assert_eq!(outcomes, vec![EditOutcome::Applied { start: 15, end: 16 }]);
    }

    #[test]
    fn fast_path_checks_context() {
        // base_rev == HEAD and `exact` sits at the offsets, but the context
        // doesn't match, so the offsets can't be trusted.
        let head = "alpha beta\n";
        let mut e = edit_at(head, "r1", 6, "beta", "gamma");
        e.anchor.prefix = "nonsense".into();
        let (out, outcomes) = apply_edits(head, "r1", "r1", Some(head), &[e]);
        assert_eq!(out, head);
        assert_eq!(outcomes, vec![EditOutcome::NotFound]);

        // The checkbox case: offsets computed on a view with an extra line
        // above land on a different space in this content. The fast path
        // must not tick "shoes"; the search finds "socks" by context.
        let view = "Note\n- [ ] socks\n- [ ] shoes\n";
        let head = "- [ ] socks\n- [ ] shoes\n";
        let mut e = edit_at(view, "r1", usv_of(view, " ] socks"), " ", "x");
        e.anchor.start = usv_of(head, " ] shoes");
        e.anchor.end = e.anchor.start + 1;
        let (out, _) = apply_edits(head, "r1", "r1", Some(view), &[e]);
        assert_eq!(out, "- [x] socks\n- [ ] shoes\n");
    }

    #[test]
    fn head_moved_anchor_still_matches() {
        let base = "# List\n\n- [ ] socks\n- [ ] shoes\n";
        let e = edit_at(base, "r1", usv_of(base, " ] shoes"), " ", "x");
        // Someone inserted a paragraph above since the client loaded r1.
        let head = "# List\n\nPack these:\n\n- [ ] socks\n- [ ] shoes\n";
        let (out, outcomes) = apply_edits(head, "r2", "r1", Some(base), &[e]);
        assert_eq!(out, "# List\n\nPack these:\n\n- [ ] socks\n- [x] shoes\n");
        assert!(outcomes[0].is_applied());
    }

    #[test]
    fn head_moved_neighbouring_line_changed() {
        // Two clients loaded r1. Client A ticked socks (now HEAD = r2). Client
        // B's anchor on shoes has a prefix that still says "- [ ] socks", so
        // full context fails; the same-line fallback must still find it.
        let base = "- [ ] socks\n- [ ] shoes\n";
        let e = edit_at(base, "r1", usv_of(base, " ] shoes"), " ", "x");
        let head = "- [x] socks\n- [ ] shoes\n";
        let (out, outcomes) = apply_edits(head, "r2", "r1", Some(base), &[e]);
        assert_eq!(out, "- [x] socks\n- [x] shoes\n");
        assert!(outcomes[0].is_applied());
    }

    #[test]
    fn duplicate_spans_nearest_original_offset_wins() {
        // Two identical items separated by filler longer than the 64-USV
        // context window, so both occurrences match the full prefix/suffix.
        let filler = "z".repeat(70);
        let base = format!("{f}\n- [ ] socks\n{f}\n{f}\n- [ ] socks\n{f}\n", f = filler);
        let first = usv_of(&base, " ] socks");
        let second = base.rfind(" ] socks").unwrap(); // ASCII: bytes == USVs
                                                      // HEAD moved: a heading was prepended since the client loaded r1.
        let head = format!("# Trip\n\n{}", base);
        let shift = "# Trip\n\n".len();

        let e2 = edit_at(&base, "r1", second, " ", "x");
        let (out, outcomes) = apply_edits(&head, "r2", "r1", Some(&base), &[e2]);
        let at = shift + second;
        assert_eq!(
            outcomes,
            vec![EditOutcome::Applied {
                start: at,
                end: at + 1
            }]
        );
        assert_eq!(&out[at..at + 1], "x");
        assert_eq!(out.matches("[x]").count(), 1);

        let e1 = edit_at(&base, "r1", first, " ", "x");
        let (_, outcomes) = apply_edits(&head, "r2", "r1", Some(&base), &[e1]);
        let at = shift + first;
        assert_eq!(
            outcomes,
            vec![EditOutcome::Applied {
                start: at,
                end: at + 1
            }]
        );
    }

    #[test]
    fn full_context_preferred_over_nearer_line_match() {
        // Edit Bob's item from a base where Alice's section was absent.
        let base = "Bob:\n- [ ] socks\n";
        let e = edit_at(base, "r1", 8, " ", "x");
        let head = "Alice:\n- [ ] socks\n\nBob:\n- [ ] socks\n";
        let (out, _) = apply_edits(head, "r2", "r1", Some(base), &[e]);
        // Alice's occurrence (USV 10) is nearer to 8 than Bob's (USV 28),
        // but only Bob's matches the full prefix "Bob:\n- [".
        assert_eq!(out, "Alice:\n- [ ] socks\n\nBob:\n- [x] socks\n");
    }

    #[test]
    fn ambiguous_line_context_is_rejected() {
        // Two identical whole-line anchors. A neighbouring edit breaks full
        // context, and line context alone ("\n" on both sides) matches both,
        // so the edit must be rejected rather than guessed by distance.
        let base = "- [ ] milk\n- [ ] eggs\n- [ ] milk\n";
        let second = base.rfind("- [ ] milk").unwrap();
        let e = edit_at(base, "r1", second, "- [ ] milk", "- [x] milk");
        let head = "Shopping for the weekend\n- [ ] milk\n- [x] eggs\n- [ ] milk\n";
        let (out, outcomes) = apply_edits(head, "r2", "r1", Some(base), &[e]);
        assert_eq!(out, head);
        assert_eq!(outcomes, vec![EditOutcome::NotFound]);
    }

    #[test]
    fn deleted_duplicate_line_is_rejected() {
        // The client ticks the second of two identical items; meanwhile that
        // line was deleted. The first is now the only same-line candidate in
        // HEAD, but the base shows the line wasn't unique, so the edit must
        // not land on it.
        let base = "- [ ] socks\n- [ ] socks\n";
        let e = edit_at(base, "r1", base.rfind(" ] socks").unwrap(), " ", "x");
        let head = "- [ ] socks\n";
        let (out, outcomes) = apply_edits(head, "r2", "r1", Some(base), &[e]);
        assert_eq!(out, head);
        assert_eq!(outcomes, vec![EditOutcome::NotFound]);
    }

    #[test]
    fn deleted_duplicate_with_full_context_is_rejected() {
        // Same, but the duplicates are far enough apart that both match the
        // full 64-USV context, so the full-context tier is the one at risk.
        let filler = "z".repeat(70);
        let base = format!("{f}\n- [ ] socks\n{f}\n{f}\n- [ ] socks\n{f}\n", f = filler);
        let second = base.rfind(" ] socks").unwrap();
        let e = edit_at(&base, "r1", second, " ", "x");
        let head = format!("{f}\n- [ ] socks\n{f}\n{f}\n", f = filler);
        let (out, outcomes) = apply_edits(&head, "r2", "r1", Some(&base), std::slice::from_ref(&e));
        assert_eq!(out, head);
        assert_eq!(outcomes, vec![EditOutcome::NotFound]);

        // A duplicate added since the base doesn't block the edit.
        let head = format!("{base}{f}\n- [ ] socks\n{f}\n", f = filler);
        let (_, outcomes) = apply_edits(&head, "r2", "r1", Some(&base), &[e]);
        assert_eq!(
            outcomes,
            vec![EditOutcome::Applied {
                start: second,
                end: second + 1
            }]
        );
    }

    #[test]
    fn line_fallback_needs_base_content() {
        // As in head_moved_neighbouring_line_changed, but without the base
        // there is no evidence the line was unique, so the fallback is off.
        let base = "- [ ] socks\n- [ ] shoes\n";
        let e = edit_at(base, "r1", usv_of(base, " ] shoes"), " ", "x");
        let head = "- [x] socks\n- [ ] shoes\n";
        let (out, outcomes) = apply_edits(head, "r2", "r1", None, &[e]);
        assert_eq!(out, head);
        assert_eq!(outcomes, vec![EditOutcome::NotFound]);
    }

    #[test]
    fn full_context_tie_goes_to_earlier_occurrence() {
        let filler = "z".repeat(70);
        // Blank line in the middle keeps the two occurrences an even number
        // of USVs apart, so there is an exact midpoint.
        let base = format!("{f}\nab\n{f}\n\n{f}\nab\n{f}\n", f = filler);
        let first = usv_of(&base, "ab");
        let second = base.rfind("ab").unwrap();
        let mut e = edit_at(&base, "r1", first, "ab", "AB");
        e.anchor.start = (first + second) / 2;
        e.anchor.end = e.anchor.start + 2;
        assert_eq!((second - first) % 2, 0);
        let (_, outcomes) = apply_edits(&base, "r2", "r1", Some(&base), &[e]);
        assert_eq!(
            outcomes,
            vec![EditOutcome::Applied {
                start: first,
                end: first + 2
            }]
        );
    }

    #[test]
    fn fast_path_requires_anchor_rev_at_head() {
        // base_rev is HEAD but the anchor was captured on another revision;
        // its offsets happen to hold `exact`, yet the context points elsewhere.
        let head = "a b\nc d\n";
        let e = Edit {
            anchor: Anchor {
                rev: "r0".into(),
                start: 1,
                end: 2,
                exact: " ".into(),
                prefix: "c".into(),
                suffix: "d\n".into(),
            },
            replacement: "-".into(),
        };
        let (out, _) = apply_edits(head, "r1", "r1", Some(head), &[e]);
        assert_eq!(out, "a b\nc-d\n");
    }

    #[test]
    fn anchor_gone_is_rejected() {
        let base = "- [ ] socks\n- [ ] shoes\n";
        let e = edit_at(base, "r1", usv_of(base, "shoes"), "shoes", "boots");
        let head = "- [ ] socks\n- [ ] sandals\n";
        let (out, outcomes) = apply_edits(head, "r2", "r1", Some(base), &[e]);
        assert_eq!(out, head);
        assert_eq!(outcomes, vec![EditOutcome::NotFound]);
    }

    #[test]
    fn same_line_context_changed_is_rejected() {
        // The item itself was renamed: the " " still exists, but not on a
        // line matching the anchor's context, so the edit must not land on
        // some other space.
        let base = "- [ ] socks\n";
        let e = edit_at(base, "r1", 3, " ", "x");
        let head = "- [ ] wool socks\n";
        let (out, outcomes) = apply_edits(head, "r2", "r1", Some(base), &[e]);
        assert_eq!(out, head);
        assert_eq!(outcomes, vec![EditOutcome::NotFound]);
    }

    #[test]
    fn empty_exact_is_rejected() {
        let head = "abc\n";
        let e = Edit {
            anchor: Anchor {
                rev: "r1".into(),
                start: 1,
                end: 1,
                exact: String::new(),
                prefix: "a".into(),
                suffix: "bc\n".into(),
            },
            replacement: "X".into(),
        };
        let (out, outcomes) = apply_edits(head, "r1", "r1", Some(head), &[e]);
        assert_eq!(out, head);
        assert_eq!(outcomes, vec![EditOutcome::NotFound]);
    }

    #[test]
    fn overlapping_edits_are_rejected() {
        let head = "one two three\n";
        let a = edit_at(head, "r1", 0, "one two", "1 2");
        let b = edit_at(head, "r1", 4, "two three", "2 3");
        let c = edit_at(head, "r1", 8, "three", "3");
        let (out, outcomes) = apply_edits(head, "r1", "r1", Some(head), &[a, b, c]);
        assert_eq!(out, head);
        assert_eq!(
            outcomes,
            vec![
                EditOutcome::Overlap,
                EditOutcome::Overlap,
                EditOutcome::Overlap
            ]
        );

        // A long span containing a shorter one, plus an unrelated edit that
        // still applies.
        let head = "abcdefgh xyz\n";
        let outer = edit_at(head, "r1", 0, "abcdefgh", "-");
        let inner = edit_at(head, "r1", 5, "fg", "+");
        let other = edit_at(head, "r1", 9, "xyz", "XYZ");
        let (out, outcomes) = apply_edits(head, "r1", "r1", Some(head), &[inner, other, outer]);
        assert_eq!(out, "abcdefgh XYZ\n");
        assert_eq!(outcomes[0], EditOutcome::Overlap);
        assert!(outcomes[1].is_applied());
        assert_eq!(outcomes[2], EditOutcome::Overlap);

        // Identical spans in one batch.
        let head = "x\n";
        let a = edit_at(head, "r1", 0, "x", "y");
        let (_, outcomes) = apply_edits(head, "r1", "r1", Some(head), &[a.clone(), a]);
        assert_eq!(outcomes, vec![EditOutcome::Overlap, EditOutcome::Overlap]);
    }

    #[test]
    fn adjacent_edits_both_apply() {
        let head = "onetwo\n";
        let a = edit_at(head, "r1", 0, "one", "1");
        let b = edit_at(head, "r1", 3, "two", "2");
        let (out, outcomes) = apply_edits(head, "r1", "r1", Some(head), &[b, a]);
        assert_eq!(out, "12\n");
        assert!(outcomes.iter().all(EditOutcome::is_applied));
    }

    #[test]
    fn multibyte_text_before_anchor() {
        // "é" is 2 bytes, "🎉" is 4: USV and byte offsets diverge.
        let head = "café 🎉\n- [ ] socks\n";
        let start = usv_of(head, " ] socks");
        assert_eq!(start, 10);
        let e = edit_at(head, "r1", start, " ", "x");
        let (out, outcomes) = apply_edits(head, "r1", "r1", Some(head), std::slice::from_ref(&e));
        assert_eq!(out, "café 🎉\n- [x] socks\n");
        let byte = head.find(" ] socks").unwrap();
        assert_eq!(
            outcomes,
            vec![EditOutcome::Applied {
                start: byte,
                end: byte + 1
            }]
        );

        // Same edit via the search path (HEAD moved, multi-byte inserted
        // before): the nearest-offset comparison must be in USVs.
        let head2 = "ñ café 🎉\n- [ ] socks\n";
        let (out, outcomes) = apply_edits(head2, "r2", "r1", Some(head), &[e]);
        assert_eq!(out, "ñ café 🎉\n- [x] socks\n");
        assert!(outcomes[0].is_applied());
    }

    #[test]
    fn fast_path_out_of_range_offsets_fall_back_to_search() {
        let head = "short\n";
        let mut e = edit_at(head, "r1", 0, "short", "long");
        e.anchor.start = 100;
        e.anchor.end = 105;
        let (out, outcomes) = apply_edits(head, "r1", "r1", Some(head), &[e]);
        assert_eq!(out, "long\n");
        assert!(outcomes[0].is_applied());
    }

    #[test]
    fn partial_batch() {
        let base = "- [ ] socks\n- [ ] shoes\n- [ ] hat\n";
        let socks = edit_at(base, "r1", 3, " ", "x");
        let shoes = edit_at(base, "r1", usv_of(base, "shoes"), "shoes", "boots");
        let hat = edit_at(base, "r1", usv_of(base, " ] hat"), " ", "x");
        // Since r1, "shoes" was renamed to "sandals".
        let head = "- [ ] socks\n- [ ] sandals\n- [ ] hat\n";
        let (out, outcomes) = apply_edits(head, "r2", "r1", Some(base), &[socks, shoes, hat]);
        assert_eq!(out, "- [x] socks\n- [ ] sandals\n- [x] hat\n");
        assert_eq!(
            rejections(&outcomes),
            vec![Rejection {
                index: 1,
                reason: RejectReason::NotFound
            }]
        );
        assert_eq!(outcomes[1], EditOutcome::NotFound);
    }

    #[test]
    fn overlapping_occurrences_are_all_candidates() {
        // match_indices would skip the occurrence at USV 1; the search must not.
        let head = "aaa\n";
        let e = Edit {
            anchor: Anchor {
                rev: "r0".into(),
                start: 1,
                end: 3,
                exact: "aa".into(),
                prefix: "a".into(),
                suffix: "\n".into(),
            },
            replacement: "b".into(),
        };
        let (out, _) = apply_edits(head, "r1", "r0", Some(head), &[e]);
        assert_eq!(out, "ab\n");
    }

    #[test]
    fn usv_range_to_bytes_bounds() {
        let s = "aé🎉";
        assert_eq!(usv_range_to_bytes(s, 0, 0), Some((0, 0)));
        assert_eq!(usv_range_to_bytes(s, 1, 2), Some((1, 3)));
        assert_eq!(usv_range_to_bytes(s, 2, 3), Some((3, 7)));
        assert_eq!(usv_range_to_bytes(s, 3, 3), Some((7, 7)));
        assert_eq!(usv_range_to_bytes(s, 3, 4), None);
        assert_eq!(usv_range_to_bytes(s, 2, 1), None);
    }

    #[test]
    fn changed_text_needs_a_unique_line() {
        let line = "- [ ] run tests\n";
        let run = line.repeat(20);
        let base = format!("# List\n\n{run}\n- [ ] ship é\n");
        // Tick the `[ ]` at byte `at` of `base`; the text there is ASCII.
        let edit = |at: usize| Edit {
            anchor: Anchor {
                rev: "r".into(),
                start: at,
                end: at + 3,
                exact: "[ ]".into(),
                prefix: base[at.saturating_sub(64)..at].into(),
                suffix: base[at + 3..].chars().take(64).collect(),
            },
            replacement: "[x]".into(),
        };
        let first = base.find("[ ]").unwrap();

        // Text inserted above, a line deleted, a line added. The first and
        // last lines of the run have a full context of their own, which a
        // neighbour takes over when they are deleted.
        for now in [
            base.replace("# List", "# A longer list"),
            base.replace("# List", &"x".repeat(60)),
            base.replacen(line, "", 1),
            base.replacen(line, &line.repeat(2), 1),
        ] {
            for i in [0, 9, 19] {
                let edits = [edit(first + i * line.len())];
                let (text, outcomes) = apply_edits_to_changed_text(&now, Some(&base), &edits);
                assert_eq!(outcomes, vec![EditOutcome::NotFound], "line {i} of {now}");
                assert_eq!(text, now);
            }
            // A line that is unique in both is found wherever it moved.
            let edits = [edit(base.rfind("[ ]").unwrap())];
            let (text, _) = apply_edits_to_changed_text(&now, Some(&base), &edits);
            assert_eq!(text, now.replace("[ ] ship", "[x] ship"));
        }

        // Unique before, but not any more.
        let edits = [edit(base.rfind("[ ]").unwrap())];
        let now = format!("{base}- [ ] ship é\n");
        let (text, _) = apply_edits_to_changed_text(&now, Some(&base), &edits);
        assert_eq!(text, now);
    }
}
