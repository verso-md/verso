use crate::canon::canonicalize;
use crate::edit::{is_spaced, occurrences, usv_range_to_bytes, LineEdits};
use crate::objects::Anchor;
use crate::tables::{is_evidence, TableContext, Tables};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use serde::Deserialize;
use std::cell::{Cell, LazyCell, OnceCell};
use unicode_normalization::UnicodeNormalization;

/// Anchor state after re-anchoring per spec Sections 14 and 15.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorState {
    /// Anchor reliably placed in current revision.
    Attached,
    /// Anchor placed, but its text has changed or may be other text; flagged for review.
    Stale,
    /// Anchor text removed or unrecoverable.
    Orphaned,
}

/// Result of re-anchoring an anchor to new content.
#[derive(Debug, Clone)]
pub struct ReanchorResult {
    pub state: AnchorState,
    pub anchor: Anchor,
}

/// Compute normalized Levenshtein similarity per spec Section 14.5.
///
/// similarity(a, b) = 1.0 - (levenshtein_distance(a, b) / max(len(a), len(b)))
/// Where len(x) counts Unicode scalar values.
/// If both are empty, returns 1.0.
fn similarity(a: &str, b: &str) -> f64 {
    let len_a = a.chars().count();
    let len_b = b.chars().count();
    if len_a == 0 && len_b == 0 {
        return 1.0;
    }
    let max_len = std::cmp::max(len_a, len_b);
    let dist = strsim::generic_levenshtein(
        &a.chars().collect::<Vec<_>>(),
        &b.chars().collect::<Vec<_>>(),
    );
    1.0 - (dist as f64 / max_len as f64)
}

/// Reusable scratch space for `bounded_levenshtein`, so a hot loop that calls it
/// once per candidate doesn't allocate a fresh pair of buffers every time.
#[derive(Default)]
struct LevenshteinScratch {
    prev: Vec<usize>,
    curr: Vec<usize>,
}

/// Levenshtein distance between `a` and `b`, bounded by `max_dist`.
///
/// Uses a diagonal band of width `2*max_dist+1` so cost is `O((|a|+|b|) * max_dist)`
/// instead of `O(|a| * |b|)`. Returns `None` as soon as it is certain the true
/// distance exceeds `max_dist`; the exact distance is otherwise identical to an
/// unbounded Levenshtein computation.
///
/// Reuses `scratch`'s buffers instead of allocating, so callers driving a hot
/// loop should pass the same `LevenshteinScratch` across calls.
fn bounded_levenshtein(
    a: &[char],
    b: &[char],
    max_dist: usize,
    scratch: &mut LevenshteinScratch,
) -> Option<usize> {
    let n = a.len();
    let m = b.len();
    if n.abs_diff(m) > max_dist {
        return None;
    }

    const INF: usize = usize::MAX / 4;
    let get = |buf: &[usize], base_lo: usize, idx: usize| -> usize {
        if idx < base_lo {
            return INF;
        }
        let off = idx - base_lo;
        if off >= buf.len() {
            INF
        } else {
            buf[off]
        }
    };

    let width = 2 * max_dist + 1;
    scratch.prev.clear();
    scratch.prev.resize(width, INF);
    scratch.curr.clear();
    scratch.curr.resize(width, INF);
    let mut prev = &mut scratch.prev;
    let mut curr = &mut scratch.curr;

    let mut prev_lo = 0usize;
    for (j, slot) in prev
        .iter_mut()
        .enumerate()
        .take(std::cmp::min(m, max_dist) + 1)
    {
        *slot = j;
    }

    for i in 1..=n {
        let lo = i.saturating_sub(max_dist);
        let hi = std::cmp::min(m, i + max_dist);

        #[cfg(test)]
        tests::LEVENSHTEIN_CELLS.with(|c| c.set(c.get() + width as u64));
        curr.iter_mut().for_each(|v| *v = INF);
        let mut row_min = INF;
        if lo == 0 {
            curr[0] = i;
            row_min = i;
        }
        for j in std::cmp::max(lo, 1)..=hi {
            let sub_cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            let del = get(prev, prev_lo, j).saturating_add(1);
            let sub = get(prev, prev_lo, j - 1).saturating_add(sub_cost);
            let ins = if j > lo {
                curr[j - lo - 1].saturating_add(1)
            } else {
                INF
            };
            let val = del.min(sub).min(ins);
            curr[j - lo] = val;
            row_min = row_min.min(val);
        }

        if row_min > max_dist {
            return None;
        }

        std::mem::swap(&mut prev, &mut curr);
        prev_lo = lo;
    }

    let dist = get(prev, prev_lo, m);
    if dist <= max_dist {
        Some(dist)
    } else {
        None
    }
}

/// Normalized Levenshtein similarity between char slices, pruned against `floor_sim`.
///
/// Equivalent to `similarity()` for any pair whose true similarity is `>= floor_sim`;
/// returns `f64::NEG_INFINITY` for pairs that fall below it (the exact value doesn't
/// matter in that case, since such a candidate can never become the new best or tie it).
///
/// Reuses `scratch`'s buffers instead of allocating, so callers driving a hot
/// loop should pass the same `LevenshteinScratch` across calls.
fn similarity_chars_bounded(
    a: &[char],
    b: &[char],
    floor_sim: f64,
    scratch: &mut LevenshteinScratch,
) -> f64 {
    let len_a = a.len();
    let len_b = b.len();
    if len_a == 0 && len_b == 0 {
        return 1.0;
    }
    let max_len = std::cmp::max(len_a, len_b);
    let floor_sim = floor_sim.max(0.0);
    let max_dist = ((max_len as f64) * (1.0 - floor_sim) + 1e-9).floor();
    let max_dist = if max_dist < 0.0 { 0 } else { max_dist as usize };

    match bounded_levenshtein(a, b, max_dist, scratch) {
        Some(dist) => 1.0 - (dist as f64 / max_len as f64),
        None => f64::NEG_INFINITY,
    }
}

/// Levenshtein distance from a fixed pattern to every prefix of a text, in one
/// pass, using Myers' bit-parallel algorithm (Myers 1999, with the global-distance
/// boundary of Hyyrö 2003).
///
/// The DP matrix has the pattern down the rows and the text across the columns.
/// After column `j`, the bottom-row score is exactly `lev(pattern, text[..j])`,
/// so one pass over `text[i..i + max_len]` yields the distance for every candidate
/// length starting at `i`. Each column costs `ceil(m / 64)` word operations,
/// where `m` is the pattern length.
struct PrefixLevenshtein {
    /// Pattern length in USVs; at least 1.
    m: usize,
    /// Number of 64-bit blocks covering the pattern.
    words: usize,
    /// `peq[class * words + b]`: bit `k` set when pattern char `64 * b + k` is
    /// the char behind `class`. Class 0 matches nothing (chars absent from the
    /// pattern).
    peq: Vec<u64>,
    classes: std::collections::HashMap<char, usize>,
    /// Vertical +1 / -1 delta bit vectors, one word per block.
    pv: Vec<u64>,
    mv: Vec<u64>,
}

impl PrefixLevenshtein {
    fn new(pattern: &[char]) -> Self {
        let m = pattern.len();
        assert!(m > 0, "PrefixLevenshtein needs a non-empty pattern");
        let words = m.div_ceil(64);
        let mut classes = std::collections::HashMap::new();
        let mut peq = vec![0u64; words];
        for (k, &c) in pattern.iter().enumerate() {
            let class = *classes.entry(c).or_insert_with(|| {
                peq.extend(std::iter::repeat_n(0u64, words));
                peq.len() / words - 1
            });
            peq[class * words + k / 64] |= 1u64 << (k % 64);
        }
        PrefixLevenshtein {
            m,
            words,
            peq,
            classes,
            pv: vec![0; words],
            mv: vec![0; words],
        }
    }

    /// The class of `c` for [`Self::for_each_prefix`]; 0 if `c` isn't in the pattern.
    fn class_of(&self, c: char) -> usize {
        self.classes.get(&c).copied().unwrap_or(0)
    }

    /// Calls `f(j, lev(pattern, text[..j]))` for `j` in `1..=text.len()`, where
    /// `text` is given as classes from [`Self::class_of`].
    fn for_each_prefix(&mut self, text: &[usize], mut f: impl FnMut(usize, usize)) {
        let words = self.words;
        let last_high = 1u64 << ((self.m - 1) % 64);
        self.pv.fill(!0);
        self.mv.fill(0);
        let mut score = self.m;
        for (idx, &class) in text.iter().enumerate() {
            let eqs = &self.peq[class * words..(class + 1) * words];
            // Horizontal delta entering the top of the block. Row 0 is
            // D[0][j] = j, so it is +1 into the first block.
            let mut hin: i8 = 1;
            let blocks = self.pv.iter_mut().zip(self.mv.iter_mut()).zip(eqs);
            for (b, ((pv_b, mv_b), &eq_b)) in blocks.enumerate() {
                let pv = *pv_b;
                let mv = *mv_b;
                let xv = eq_b | mv;
                let eq = if hin < 0 { eq_b | 1 } else { eq_b };
                let xh = ((eq & pv).wrapping_add(pv) ^ pv) | eq;
                let mut ph = mv | !(xh | pv);
                let mut mh = pv & xh;
                let high = if b + 1 == words {
                    last_high
                } else {
                    1u64 << 63
                };
                let hout: i8 = if ph & high != 0 {
                    1
                } else if mh & high != 0 {
                    -1
                } else {
                    0
                };
                ph <<= 1;
                mh <<= 1;
                if hin < 0 {
                    mh |= 1;
                } else if hin > 0 {
                    ph |= 1;
                }
                *pv_b = mh | !(xv | ph);
                *mv_b = ph & xv;
                hin = hout;
            }
            // `hin` is now the delta along the pattern's last row.
            score = score.wrapping_add_signed(hin as isize);
            f(idx + 1, score);
        }
    }
}

/// Extract prefix context (up to `max_len` USVs before `start`) from the document `chars`.
fn extract_prefix_n(chars: &[char], start: usize, max_len: usize) -> String {
    let prefix_start = start.saturating_sub(max_len);
    chars[prefix_start..start].iter().collect()
}

/// Extract prefix context (up to 64 USVs before `start`) from the document `chars`.
fn extract_prefix(chars: &[char], start: usize) -> String {
    extract_prefix_n(chars, start, 64)
}

/// Extract suffix context (up to `max_len` USVs after `end`) from the document `chars`.
fn extract_suffix_n(chars: &[char], end: usize, max_len: usize) -> String {
    let suffix_end = std::cmp::min(chars.len(), end + max_len);
    chars[end..suffix_end].iter().collect()
}

/// Extract suffix context (up to 64 USVs after `end`) from the document `chars`.
fn extract_suffix(chars: &[char], end: usize) -> String {
    extract_suffix_n(chars, end, 64)
}

/// Re-anchor a zero-length anchor by its saved `prefix`/`suffix` alone.
///
/// Among the positions whose surrounding text equals the context, the stored
/// offset wins if it is one of them; otherwise the match must be unique. No
/// match, several matches, or no context at all (outside an empty document,
/// spec §14 precondition) leaves the anchor ORPHANED and unchanged, so
/// `suggest apply` refuses it rather than inserting at a guessed position.
///
/// The context is kept as-is rather than re-extracted: a match proves it still
/// equals the surrounding text, and the original (block-clamped at creation)
/// is less sensitive to edits in neighbouring blocks than a fresh 64-USV window.
fn reanchor_zero_length(anchor: &Anchor, new_chars: &[char], new_rev: &str) -> ReanchorResult {
    let orphaned = || ReanchorResult {
        state: AnchorState::Orphaned,
        anchor: anchor.clone(),
    };
    let prefix: Vec<char> = anchor.prefix.chars().collect();
    let suffix: Vec<char> = anchor.suffix.chars().collect();

    let pos = if prefix.is_empty() && suffix.is_empty() {
        if !new_chars.is_empty() {
            return orphaned();
        }
        0
    } else {
        let matches: Vec<usize> = (prefix.len()..=new_chars.len().saturating_sub(suffix.len()))
            .filter(|&p| new_chars[..p].ends_with(&prefix) && new_chars[p..].starts_with(&suffix))
            .collect();
        if matches.contains(&anchor.start) {
            anchor.start
        } else if let [only] = matches[..] {
            only
        } else {
            return orphaned();
        }
    };

    ReanchorResult {
        state: AnchorState::Attached,
        anchor: Anchor {
            rev: new_rev.to_string(),
            start: pos,
            end: pos,
            exact: String::new(),
            prefix: anchor.prefix.clone(),
            suffix: anchor.suffix.clone(),
        },
    }
}

/// What an anchor's stored context says about a place its text is found (spec
/// Section 14.7).
struct StoredContext {
    /// The part of the prefix that is in the anchored text's own block.
    before: Vec<char>,
    /// The part of the suffix that is.
    after: Vec<char>,
    /// Whether the anchored text began, and ended, inside a word.
    in_word: (bool, bool),
    /// For matches in a table, if the anchored text can have been in one.
    in_table: Option<TableContext>,
    /// Whether `before`, and `after`, fit in the new text. This is remembered by position
    /// alone, so a `StoredContext` must only be used with one new text.
    last_fit: (LastAnswer, LastAnswer),
}

/// The last answer about a place in a text, and from where to where it is the answer. An
/// anchor on whitespace can match everywhere in a long run of it, and all of the run is read
/// to answer for one place. So matches are to be tried from first to last: the answer is
/// remembered from the place asked about to the end of the run.
#[derive(Default)]
struct LastAnswer(Cell<(usize, usize, bool)>);

impl LastAnswer {
    /// `find` returns the answer for `at`, and before which place it is still the same.
    fn get_or_find(&self, at: usize, find: impl FnOnce() -> (bool, usize)) -> bool {
        let (from, to, answer) = self.0.get();
        if (from..to).contains(&at) {
            return answer;
        }
        let (answer, to) = find();
        self.0.set((at, to, answer));
        answer
    }
}

/// How a match compares with what the anchor's text had around it.
#[derive(Clone, Copy)]
struct Fit {
    /// It begins or ends inside a word or number, where the anchored text didn't.
    cut: bool,
    before: bool,
    after: bool,
    /// Too little of what was around it is left, by the rule for tables if it is in one.
    is_elsewhere: bool,
}

impl Fit {
    /// The match may be other text: an anchor placed here is STALE.
    fn is_doubtful(self) -> bool {
        self.cut || self.is_elsewhere
    }

    /// Nothing next to the text has changed.
    fn is_unchanged(self) -> bool {
        !self.cut && self.before && self.after
    }
}

impl StoredContext {
    fn new(anchor: &Anchor) -> Self {
        let mut text: Vec<char> = anchor.prefix.chars().collect();
        let start = text.len();
        text.extend(anchor.exact.chars());
        let end = text.len();
        text.extend(anchor.suffix.chars());
        let code = CodeLines::new(false);
        StoredContext {
            before: own_before(&text, start, end, &code).to_vec(),
            after: own_after(&text, end, &code).to_vec(),
            in_word: (is_in_word(&text, start), is_in_word(&text, end)),
            in_table: TableContext::new(&text, start..end),
            last_fit: Default::default(),
        }
    }

    /// Whether `start..end` begins or ends inside a word, where the anchored text didn't.
    fn is_cut(&self, new_chars: &[char], start: usize, end: usize) -> bool {
        (is_in_word(new_chars, start) && !self.in_word.0)
            || (is_in_word(new_chars, end) && !self.in_word.1)
    }

    fn fit(&self, new: &NewText, start: usize, end: usize) -> Fit {
        let new_chars = &new.chars[..];
        let cut = self.is_cut(new_chars, start, end);
        if let Some(stored) = &self.in_table {
            let tables = new.tables();
            if let Some(at) = tables.locate(new_chars, start..end) {
                let changes = tables.compare(stored, &at);
                return Fit {
                    cut,
                    before: changes.before,
                    after: changes.after,
                    is_elsewhere: changes.is_doubtful,
                };
            }
        }
        let (before, after) = self.fits_in_block(new, start, end);
        Fit {
            cut,
            before,
            after,
            is_elsewhere: !(before || after),
        }
    }

    /// Whether the prefix and the suffix fit, by the rule for text that isn't in a table.
    fn fits_in_block(&self, new: &NewText, start: usize, end: usize) -> (bool, bool) {
        let text = &new.chars[..];
        let is_space = |c: &&char| c.is_whitespace();
        let before = if self.before.is_empty() {
            begins_block(new, start, end)
        } else {
            self.last_fit.0.get_or_find(start, || {
                let (before, after) = text.split_at(start);
                let fits = begins_with_ignoring_ws(before.iter().rev(), self.before.iter().rev());
                // The same up to the end of the whitespace that is before `start`, if that
                // was compared at all.
                let is_compared = [before, &self.before]
                    .iter()
                    .all(|text| text.last().is_some_and(|c| c.is_whitespace()));
                let spaces = after.iter().take_while(|c| is_compared && is_space(c));
                (fits, start + spaces.count() + 1)
            })
        };
        let after = self.last_fit.1.get_or_find(end, || {
            let rest = text[end..].iter();
            if self.after.is_empty() {
                // The same up to the end of the line, or the next text on it.
                let next = end + rest.take_while(|c| is_space(c) && **c != '\n').count();
                (ends_block(new, next), next + 1)
            } else {
                // The same up to the end of the whitespace, if that was compared at all.
                let is_compared = self.after[0].is_whitespace();
                let spaces = rest.clone().take_while(|c| is_compared && is_space(c));
                let to = end + spaces.count().max(1);
                (begins_with_ignoring_ws(rest, self.after.iter()), to)
            }
        });
        (before, after)
    }

    /// Whether `exact` is also outside of the tables, with some of its text around it.
    fn is_outside_tables(&self, new: &NewText, exact: &str) -> bool {
        let len = exact.chars().count();
        let has_evidence = |context: &[char]| context.iter().any(|&c| is_evidence(c));
        let has_evidence = (has_evidence(&self.before), has_evidence(&self.after));
        occurrences(new.text, exact).any(|(_, start)| {
            let end = start + len;
            let (before, after) = self.fits_in_block(new, start, end);
            ((before && has_evidence.0) || (after && has_evidence.1))
                && !self.is_cut(&new.chars, start, end)
                && new.tables().locate(&new.chars, start..end).is_none()
        })
    }
}

/// The text that anchors are re-anchored to, with what is derived from it when the first
/// anchor needs it. All anchors of a commit share it.
pub(crate) struct NewText<'a> {
    text: &'a str,
    chars: Vec<char>,
    /// [`markdown_plaintext_ws_map`] of the text, for Step 2c.
    plaintext: OnceCell<(String, Vec<PlainTextMapEntry>)>,
    /// [`normalize_ws`] of the text, to see whether an anchor's text is in it, and how often.
    normalized: OnceCell<String>,
    tables: OnceCell<Tables>,
    code: CodeLines,
}

impl<'a> NewText<'a> {
    pub(crate) fn new(text: &'a str) -> Self {
        #[cfg(test)]
        tests::NEW_TEXT_COUNT.with(|c| c.set(c.get() + 1));

        NewText {
            text,
            chars: text.chars().collect(),
            plaintext: OnceCell::new(),
            normalized: OnceCell::new(),
            tables: OnceCell::new(),
            code: CodeLines::new(true),
        }
    }

    fn tables(&self) -> &Tables {
        self.tables.get_or_init(|| Tables::new(&self.chars))
    }

    fn plaintext(&self) -> &(String, Vec<PlainTextMapEntry>) {
        self.plaintext
            .get_or_init(|| markdown_plaintext_ws_map(self.text))
    }

    /// Whether `exact` is more than once in the text, or in what it renders to, any run of
    /// whitespace matching any other.
    fn has_copies_of(&self, exact: &str) -> bool {
        let exact = normalize_ws(exact);
        let is_repeated_in = |text| find_all_overlapping(text, &exact, 2).len() > 1;
        is_repeated_in(self.normalized()) || is_repeated_in(&self.plaintext().0)
    }

    fn normalized(&self) -> &str {
        self.normalized.get_or_init(|| normalize_ws(self.text))
    }

    /// Whether the text has that of `anchor` at its offsets, in the source or in what it
    /// renders to, any run of whitespace matching any other.
    pub(crate) fn holds(&self, anchor: &Anchor) -> bool {
        let span = self.chars.get(anchor.start..anchor.end);
        span.is_some_and(|span| {
            normalize_ws(&String::from_iter(span)) == normalize_ws(&anchor.exact)
        }) || self.renders_to(anchor.start, anchor.end, &anchor.exact)
    }

    /// Whether what the USV span `start..end` of the text renders to, apart from whitespace
    /// at its ends, is `exact`, any run of whitespace matching any other.
    fn renders_to(&self, start: usize, end: usize, exact: &str) -> bool {
        if start >= end || end > self.chars.len() {
            return false;
        }
        let len = |chars: &[char]| chars.iter().map(|c| c.len_utf8()).sum::<usize>();
        let from = len(&self.chars[..start]);
        let to = from + len(&self.chars[start..end]);
        let (plain, map) = self.plaintext();
        // The last entry is for the end of the text.
        let mut own = (map[..map.len() - 1].iter())
            .filter(|&&(_, src_start, src_end)| from <= src_start && src_end <= to)
            .map(|&(at, ..)| at);
        let Some(first) = own.next() else {
            return false;
        };
        let last = own.next_back().unwrap_or(first);
        let last_len = plain[last..].chars().next().map_or(0, char::len_utf8);
        plain[first..last + last_len].trim() == normalize_ws(exact).trim()
    }
}

/// Whether `text` begins with `part`, any run of whitespace matching any other.
fn begins_with_ignoring_ws<'a>(
    text: impl Iterator<Item = &'a char>,
    part: impl Iterator<Item = &'a char>,
) -> bool {
    let (mut text, mut part) = (text.peekable(), part.peekable());
    while let Some(want) = part.next() {
        let Some(got) = text.next() else {
            return false;
        };
        if want.is_whitespace() && got.is_whitespace() {
            while part.next_if(|c| c.is_whitespace()).is_some() {}
            while text.next_if(|c| c.is_whitespace()).is_some() {}
        } else if want != got {
            return false;
        }
    }
    true
}

/// Where the line that `at` is on begins.
fn line_begin(text: &[char], at: usize) -> usize {
    text[..at]
        .iter()
        .rposition(|&c| c == '\n')
        .map_or(0, |i| i + 1)
}

/// Where the line that `at` is on ends, before its line break.
pub(crate) fn line_end(text: &[char], at: usize) -> usize {
    text[at..]
        .iter()
        .position(|&c| c == '\n')
        .map_or(text.len(), |i| at + i)
}

/// The text before `start..end` in the old text `text` that is in the same block:
/// back to the line that starts the block, without that line's markers (Section 14.7).
fn own_before<'a>(text: &'a [char], start: usize, end: usize, code: &CodeLines) -> &'a [char] {
    let mut begin = line_begin(text, start);
    let mut line_end = first_line_end(text, start, end);
    loop {
        if let Some(markers) = first_line_markers(text, begin, line_end, code) {
            begin = (begin + markers).min(start);
            break;
        }
        line_end = begin - 1;
        begin = line_begin(text, line_end);
    }
    let own = &text[begin..start];
    &own[quote_markers(own)..]
}

/// Whether nothing is before `start..end` in its block of the new text: its own
/// context before is empty. Unlike [`own_before`], this doesn't read the block.
fn begins_block(new: &NewText, start: usize, end: usize) -> bool {
    let text = &new.chars[..];
    // Markers aren't this long, and there can be many matches on a long line.
    if start > 64 && !text[start - 65..start].contains(&'\n') {
        return false;
    }
    let begin = line_begin(text, start);
    first_line_markers(text, begin, first_line_end(text, start, end), &new.code)
        .is_some_and(|markers| is_blank(&text[(begin + markers).min(start)..start]))
}

/// The end of the line that the match `start..end` begins on, or of the match if
/// that is first. That line may be a heading or list item because of the match.
fn first_line_end(text: &[char], start: usize, end: usize) -> usize {
    line_end(&text[..end], start)
}

/// The text after `end`, where a match ends, in the old text `text` that is in the
/// same block: up to the next line that isn't (Section 14.7).
fn own_after<'a>(text: &'a [char], end: usize, code: &CodeLines) -> &'a [char] {
    let mut begin = line_begin(text, end);
    let mut own_end = line_end(text, end);
    while !is_last_line(text, begin, own_end, code) {
        begin = own_end + 1;
        own_end = line_end(text, begin);
    }
    let own = &text[end..own_end];
    let kept = own.iter().rposition(|c| !c.is_whitespace());
    &own[..kept.map_or(0, |i| i + 1)]
}

/// Whether nothing is after `end`, where a match ends, in its block of the new text:
/// its own context after is empty.
fn ends_block(new: &NewText, end: usize) -> bool {
    let text = &new.chars[..];
    let rest = text[end..].iter().take_while(|&&c| c != '\n');
    if !rest.clone().all(|c| c.is_whitespace()) {
        return false;
    }
    is_last_line(text, line_begin(text, end), end + rest.count(), &new.code)
}

/// If the line `begin..end` of `text` is the first of its block, how many characters
/// of it are markers.
fn first_line_markers(text: &[char], begin: usize, end: usize, code: &CodeLines) -> Option<usize> {
    let line = &text[begin..end];
    if let Some(markers) = block_start(line) {
        return Some(markers);
    }
    if begin == 0 {
        return Some(0);
    }
    let previous = &text[line_begin(text, begin - 1)..begin - 1];
    let is_first = is_closed(previous) || is_split(text, begin, line, code);
    is_first.then_some(0)
}

/// Whether the line `begin..end` of `text` is the last of its block.
fn is_last_line(text: &[char], begin: usize, end: usize, code: &CodeLines) -> bool {
    if end == text.len() || is_closed(&text[begin..end]) {
        return true;
    }
    let next = &text[end + 1..line_end(text, end + 1)];
    is_blank(next) || block_start(next).is_some() || is_split(text, end + 1, next, code)
}

/// Whether `line`, which begins at `begin` in `text`, is in another block than the
/// line before it because a block quote opens or indented code ends there, or at the end of its quote.
fn is_split(text: &[char], begin: usize, line: &[char], code: &CodeLines) -> bool {
    let previous_begin = line_begin(text, begin - 1);
    let previous = &text[previous_begin..begin - 1];
    if (code.is_whole || previous_begin > 0) && quote_depth(line) > quote_depth(previous) {
        return true;
    }
    if is_indented(line) && quote_depth(line) == quote_depth(previous) {
        return false;
    }
    is_indented(previous) && code.contains(text, previous_begin)
}

/// The lines of one text that are indented code. They are found once, when they are first
/// needed: that can depend on all lines above, and each line can have a match.
struct CodeLines {
    /// If not, the text is what an anchor stored. Its first line may lack its beginning,
    /// with the quote markers and indentation, so it never shows a split.
    is_whole: bool,
    /// Where they begin.
    begins: OnceCell<Vec<usize>>,
}

impl CodeLines {
    fn new(is_whole: bool) -> Self {
        CodeLines {
            is_whole,
            begins: OnceCell::new(),
        }
    }

    /// Whether the line of `text` that begins at `begin` is code. `text` is always the same.
    fn contains(&self, text: &[char], begin: usize) -> bool {
        let begins = self.begins.get_or_init(|| self.find(text));
        begins.binary_search(&begin).is_ok()
    }

    fn find(&self, text: &[char]) -> Vec<usize> {
        let mut begins = Vec::new();
        let mut begin = 0;
        let mut above: Option<&[char]> = None;
        // Whether the line above is code, until it is set for `line`.
        let mut is_code = false;
        for line in text.split(|&c| c == '\n') {
            // Indented lines are code unless they continue a paragraph.
            is_code = is_indented(line)
                && above.map_or(self.is_whole, |above| {
                    let is_above_known = self.is_whole || begin > above.len() + 1;
                    is_code
                        || is_closed(above)
                        || (is_above_known && quote_depth(line) > quote_depth(above))
                });
            if is_code {
                begins.push(begin);
            }
            begin += line.len() + 1;
            above = Some(line);
        }
        begins
    }
}

/// How many block quotes the markers at the beginning of `line` are for.
fn quote_depth(line: &[char]) -> usize {
    let markers = &line[..quote_markers(line)];
    markers.iter().filter(|&&c| c == '>').count()
}

/// Whether `line` is indented like code, by 4 columns or more after quote markers.
fn is_indented(line: &[char]) -> bool {
    let mut markers = line[..quote_markers(line)].iter().peekable();
    let mut columns = 0;
    while let Some(c) = markers.next() {
        match c {
            '>' => {
                columns = 0;
                markers.next_if(|&&c| c == ' ');
            }
            '\t' => columns += 4 - columns % 4,
            _ => columns += 1,
        }
    }
    columns >= 4
}

/// How many characters of whitespace and block quote markers `line` begins with.
pub(crate) fn quote_markers(line: &[char]) -> usize {
    line.iter()
        .take_while(|&&c| c == '>' || c.is_whitespace())
        .count()
}

pub(crate) fn is_blank(line: &[char]) -> bool {
    quote_markers(line) == line.len()
}

/// Whether `rest`, a line without the markers it begins with, is a block, or the edge of
/// one, on its own: a heading, a code fence, a line of HTML, a thematic break or a setext
/// underline. `is_uniform` is whether it begins at the line's [`uniform_begin`] or after.
fn is_one_line_block(rest: &[char], is_uniform: bool) -> bool {
    heading_marker(rest).is_some()
        || rest.starts_with(&['`'; 3])
        || rest.starts_with(&['~'; 3])
        || rest.starts_with(&['<'])
        || (is_uniform && matches!(rest.first(), Some('-' | '=' | '*' | '_')))
}

/// From where on `line` has only one character, repeated, and whitespace. This is looked up
/// once per line: it can have many list markers, and what is after each may be a rule.
fn uniform_begin(line: &[char]) -> usize {
    let Some(last) = line.iter().rfind(|c| !c.is_whitespace()) else {
        return 0;
    };
    line.iter()
        .rposition(|c| c != last && !c.is_whitespace())
        .map_or(0, |i| i + 1)
}

/// Whether no block goes on from `line` to the next one: apart from the markers of
/// list items, footnotes and link definitions, it is blank or a one-line block.
pub(crate) fn is_closed(line: &[char]) -> bool {
    let uniform_begin = uniform_begin(line);
    let mut at = quote_markers(line);
    while !is_one_line_block(&line[at..], at >= uniform_begin) {
        let rest = &line[at..];
        let Some(len) = list_marker(rest).or_else(|| label_marker(rest)) else {
            return rest.is_empty();
        };
        at += len;
        at += quote_markers(&line[at..]);
    }
    true
}

/// If `line` starts a block, how many characters of it are markers: of quotes, list
/// items, tasks, headings, footnotes and link definitions.
pub(crate) fn block_start(line: &[char]) -> Option<usize> {
    let uniform_begin = uniform_begin(line);
    let mut at = quote_markers(line);
    let mut starts = false;
    loop {
        let rest = &line[at..];
        let marker = heading_marker(rest)
            .or_else(|| list_marker(rest))
            .or_else(|| label_marker(rest));
        if is_one_line_block(rest, at >= uniform_begin) && heading_marker(rest).is_none() {
            return Some(at);
        }
        let Some(len) = marker else {
            return starts.then_some(at);
        };
        starts = true;
        at += len;
        at += quote_markers(&line[at..]);
    }
}

/// `len`, if whitespace or the end of `line` follows there.
fn marker_ending_at(line: &[char], len: usize) -> Option<usize> {
    line.get(len)
        .is_none_or(|c| c.is_whitespace())
        .then_some(len)
}

fn heading_marker(line: &[char]) -> Option<usize> {
    let hashes = line.iter().take_while(|&&c| c == '#').count();
    marker_ending_at(line, hashes).filter(|_| (1..=6).contains(&hashes))
}

/// The marker of a list item, with its task checkbox if it has one.
fn list_marker(line: &[char]) -> Option<usize> {
    let len = match line.first()? {
        '-' | '+' | '*' => 1,
        _ => {
            let digits = line.iter().take_while(|c| c.is_ascii_digit()).count();
            if !(1..=9).contains(&digits) || !matches!(line.get(digits), Some('.' | ')')) {
                return None;
            }
            digits + 1
        }
    };
    marker_ending_at(line, len)?;
    let content = len + line[len..].iter().take_while(|c| c.is_whitespace()).count();
    match line[content..] {
        ['[', ' ' | 'x' | 'X', ']', ..] => {
            Some(marker_ending_at(&line[content..], 3).map_or(len, |task| content + task))
        }
        _ => Some(len),
    }
}

/// The `[label]:` of a footnote or link definition.
fn label_marker(line: &[char]) -> Option<usize> {
    if line.first() != Some(&'[') {
        return None;
    }
    let close = line.iter().position(|&c| c == ']')?;
    (close > 1 && line.get(close + 1) == Some(&':')).then_some(close + 2)
}

/// An anchor's text found at `start..end`: ATTACHED, or STALE if that may be other
/// text. `exact` is the text to store.
fn placed(
    new_chars: &[char],
    new_rev: &str,
    (start, end): (usize, usize),
    exact: String,
    is_doubtful: bool,
) -> ReanchorResult {
    ReanchorResult {
        state: if is_doubtful {
            AnchorState::Stale
        } else {
            AnchorState::Attached
        },
        anchor: Anchor {
            rev: new_rev.to_string(),
            start,
            end,
            exact,
            prefix: extract_prefix(new_chars, start),
            suffix: extract_suffix(new_chars, end),
        },
    }
}

/// Re-anchor an anchor from its original revision to new content.
///
/// Implements the 4-step algorithm from spec Section 14.
pub fn reanchor(anchor: &Anchor, new_content: &str, new_rev: &str) -> ReanchorResult {
    reanchor_to(anchor, &NewText::new(new_content), new_rev)
}

/// [`reanchor`], for one of several anchors that are re-anchored to the same text.
fn reanchor_to(anchor: &Anchor, new: &NewText, new_rev: &str) -> ReanchorResult {
    let new_chars = &new.chars[..];
    let doc_len = new_chars.len();
    let exact_chars: Vec<char> = anchor.exact.chars().collect();
    let exact_len = exact_chars.len();

    // Precondition: empty document with non-empty exact text → ORPHANED
    if doc_len == 0 && exact_len > 0 {
        return ReanchorResult {
            state: AnchorState::Orphaned,
            anchor: anchor.clone(),
        };
    }

    // Zero-length anchors (e.g. a suggestion on a blank line) match at any
    // offset, so Steps 1-4 can't locate them. Resolve them by their saved
    // context alone (see `reanchor_zero_length`).
    if exact_len == 0 {
        return reanchor_zero_length(anchor, new_chars, new_rev);
    }

    let context = StoredContext::new(anchor);
    let place_as = |start: usize, end: usize, doubtful: bool| {
        placed(
            new_chars,
            new_rev,
            (start, end),
            anchor.exact.clone(),
            doubtful,
        )
    };
    let place =
        |start: usize, end: usize| place_as(start, end, context.fit(new, start, end).is_doubtful());

    // Step 1: Exact Position Match (Section 14.1)
    let in_place = anchor
        .start
        .checked_add(exact_len)
        .filter(|&end| new_chars.get(anchor.start..end) == Some(&exact_chars[..]));
    if let Some(end) = in_place {
        let fit = context.fit(new, anchor.start, end);
        // In a table, there may be nothing around it that says which cell it is. That is
        // only a reason for doubt if it isn't where it was.
        if fit.is_unchanged() {
            return place_as(anchor.start, end, false);
        }
        // Text that became part of a word was edited here if all the context it had
        // still fits. Otherwise, it may have moved elsewhere.
        let edited_here =
            (fit.before || context.before.is_empty()) && (fit.after || context.after.is_empty());
        if !fit.is_doubtful() || (fit.cut && edited_here) {
            return place(anchor.start, end);
        }
    }

    // Step 1b: Table Search (Section 14.8)
    let mut in_table = None;
    if let Some(stored) = &context.in_table {
        let is_cut = |start, end| context.is_cut(new_chars, start, end);
        let found = new.tables().find(stored, anchor.start, new_chars, is_cut);
        if let Some((at, is_unsure)) = found {
            // What is stored may be other text with a `|`, and that is still there.
            if stored.has_row_of_dashes || !context.is_outside_tables(new, &anchor.exact) {
                return place_as(at.start, at.end, is_unsure);
            }
            in_table = Some(at);
        }
    }

    let result = search_text(anchor, &context, new, new_rev, in_place.is_some());
    match in_table {
        Some(at) if result.state == AnchorState::Orphaned => place_as(at.start, at.end, true),
        _ => result,
    }
}

/// Steps 2 to 4, which look for the anchored text wherever it is. `is_in_place` is whether it
/// is also at its old offsets.
fn search_text(
    anchor: &Anchor,
    context: &StoredContext,
    new: &NewText,
    new_rev: &str,
    is_in_place: bool,
) -> ReanchorResult {
    let (new_content, new_chars) = (new.text, &new.chars[..]);
    let exact_chars: Vec<char> = anchor.exact.chars().collect();
    let exact_len = exact_chars.len();
    let place = |start: usize, end: usize| {
        let is_doubtful = context.fit(new, start, end).is_doubtful();
        let exact = anchor.exact.clone();
        placed(new_chars, new_rev, (start, end), exact, is_doubtful)
    };

    // Step 2: Exact Text Search (Section 14.2). What Steps 2 and 2b find is in the
    // normalized text too. All anchors share that, so if the text is gone, as it is for most
    // that get here again and again, one search is enough for both.
    let normalized_exact = normalize_ws(&anchor.exact);
    let is_there = new.normalized().contains(&normalized_exact);
    let occurrences = if is_there {
        find_all_exact(new_content, &anchor.exact)
    } else {
        Vec::new()
    };

    match occurrences.len() {
        1 => return place(occurrences[0], occurrences[0] + exact_len),
        n if n > 1 => {
            // Step 3: Context-Scored Exact Matches (Section 14.3)
            return step3_context_scored(anchor, context, new, new_rev, &occurrences, is_in_place);
        }
        _ => {
            // Step 2b: Whitespace-Normalized Text Search (Section 14.2b).
            // Anchors captured from rendered DOM text join hard-wrapped source
            // lines with spaces, so a byte-exact search (Step 2) against raw
            // Markdown routinely finds nothing even though the text is present
            // verbatim modulo whitespace.
            let ws_matches = if is_there {
                ws_insensitive_matches(new_content, &anchor.exact, 2)
            } else {
                Vec::new()
            };
            if let [byte_range] = &ws_matches[..] {
                let start = new_content[..byte_range.start].chars().count();
                let end = new_content[..byte_range.end].chars().count();
                return place(start, end);
            }
            // Step 2c: Markdown-Normalized Text Search (Section 14.2c).
            // Anchors captured from rendered DOM text also lose inline Markdown
            // syntax (`**bold**`, `*em*`, `` `code` ``, `[text](url)`), which
            // Step 2b's whitespace-only normalization doesn't recover. Render
            // the source to the same plain text a Markdown renderer would show
            // and retry the whitespace-normalized search against that.
            if !normalized_exact.trim().is_empty() {
                let (plain, map) = new.plaintext();
                // Overlapping occurrences count: with block separators,
                // `"a a"` occurs twice in the render `"a a a"`.
                let md_matches = find_all_overlapping(plain, &normalized_exact, 2);
                if let [pos] = md_matches[..] {
                    // Map only the non-whitespace core of the match: a
                    // leading or trailing space may be a block separator,
                    // which maps to the previous block's end, and the
                    // span would otherwise take in the blank line or the
                    // next block's markers. The end comes from the last
                    // matched character's own source end, not the next
                    // output character's start, so source that renders
                    // to nothing (an image, closing `**`) between them
                    // stays out of the span.
                    let lead = normalized_exact.len() - normalized_exact.trim_start().len();
                    let trail = normalized_exact.len() - normalized_exact.trim_end().len();
                    let start_byte = plaintext_src_start(map, pos + lead);
                    let end_byte = plaintext_src_end(map, pos + normalized_exact.len() - trail);
                    let start = new_content[..start_byte].chars().count();
                    let end = new_content[..end_byte].chars().count();
                    return place(start, end);
                }
            }
            // Zero (or ambiguous) normalized matches → proceed to Step 4
        }
    }

    // Step 4: Fuzzy Search (Section 14.4)
    let mut result = step4_fuzzy_search(anchor, new_chars, new_rev, &exact_chars);
    if result.state == AnchorState::Attached {
        let (start, end) = (result.anchor.start, result.anchor.end);
        if context.fit(new, start, end).is_doubtful() {
            result.state = AnchorState::Stale;
        }
    }
    result
}

/// Collapse runs of whitespace (including newlines) to a single space.
pub fn normalize_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_was_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_was_space {
                out.push(' ');
                prev_was_space = true;
            }
        } else {
            out.push(ch);
            prev_was_space = false;
        }
    }
    out
}

/// The text of the USV span `start..end` of `content`, or `None` if the span is
/// inverted or runs past the end of `content`.
fn usv_span(content: &str, start: usize, end: usize) -> Option<String> {
    if start > end {
        return None;
    }
    let mut chars = content.chars();
    // `nth(n)` consumes n + 1 chars; skip `start` of them, then take the span.
    if start > 0 && chars.nth(start - 1).is_none() {
        return None;
    }
    let len = end - start;
    let span: String = chars.by_ref().take(len).collect();
    (span.chars().count() == len).then_some(span)
}

/// Whether the USV span `anchor.start..anchor.end` of `content` holds `text`,
/// modulo whitespace runs (see [`normalize_ws`]). Out-of-range spans don't match.
fn span_matches_ignoring_ws(content: &str, anchor: &Anchor, text: &str) -> bool {
    usv_span(content, anchor.start, anchor.end)
        .is_some_and(|span| normalize_ws(&span) == normalize_ws(text))
}

/// Whether `anchor.exact` is exactly the source text at USV offsets
/// `anchor.start..anchor.end` of `content` (the revision `anchor.rev` names),
/// as spec §16.2 requires of a newly created suggestion's anchor.
pub fn anchor_holds_exact(content: &str, anchor: &Anchor) -> bool {
    usv_span(content, anchor.start, anchor.end).is_some_and(|span| span == anchor.exact)
}

/// Like `normalize_ws`, but also records, for each byte offset in the
/// normalized output, the corresponding byte offset in the original string.
fn normalize_ws_with_map(s: &str) -> (String, Vec<(usize, usize)>) {
    let mut out = String::with_capacity(s.len());
    let mut map = Vec::new();
    let mut prev_was_space = false;
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace() {
            if !prev_was_space {
                map.push((out.len(), idx));
                out.push(' ');
                prev_was_space = true;
            }
        } else {
            map.push((out.len(), idx));
            out.push(ch);
            prev_was_space = false;
        }
    }
    map.push((out.len(), s.len()));
    (out, map)
}

/// Map a byte offset in a `normalize_ws_with_map` output back to the original string.
fn map_ws_offset(map: &[(usize, usize)], out_pos: usize) -> usize {
    let idx = map
        .binary_search_by_key(&out_pos, |&(o, _)| o)
        .unwrap_or_else(|i| i.min(map.len() - 1));
    map[idx].1
}

/// One step-2c output character: `(output byte offset, source start, source
/// end)`, where `source start..source end` is the byte range of the Markdown
/// source that produced it.
type PlainTextMapEntry = (usize, usize, usize);

/// Push `ch` onto `out`, collapsing it into the preceding whitespace run (if
/// any) exactly like `normalize_ws`, and record the mapping from the pushed
/// output byte offset back to `src` in the original Markdown source.
fn push_ws_normalized_char(
    out: &mut String,
    map: &mut Vec<PlainTextMapEntry>,
    prev_was_space: &mut bool,
    ch: char,
    src: std::ops::Range<usize>,
) {
    if ch.is_whitespace() {
        if !*prev_was_space {
            map.push((out.len(), src.start, src.end));
            out.push(' ');
            *prev_was_space = true;
        }
    } else {
        map.push((out.len(), src.start, src.end));
        out.push(ch);
        *prev_was_space = false;
    }
}

/// Source start of the step-2c output character at `out_pos` (or the next one
/// after it), or the end of rendered content for `out_pos == out.len()`.
fn plaintext_src_start(map: &[PlainTextMapEntry], out_pos: usize) -> usize {
    let idx = map
        .binary_search_by_key(&out_pos, |&(o, _, _)| o)
        .unwrap_or_else(|i| i.min(map.len() - 1));
    map[idx].1
}

/// Source end of the last step-2c output character before `out_end`.
fn plaintext_src_end(map: &[PlainTextMapEntry], out_end: usize) -> usize {
    let idx = map.partition_point(|&(o, _, _)| o < out_end);
    if idx == 0 {
        map[0].1
    } else {
        map[idx - 1].2
    }
}

/// Byte offsets of every occurrence of `needle` in `haystack`, including
/// overlapping ones, stopping after `limit` of them.
fn find_all_overlapping(haystack: &str, needle: &str, limit: usize) -> Vec<usize> {
    let found = occurrences(haystack, needle).take(limit);
    found.map(|(at, _)| at).collect()
}

/// Whether `tag` opens a block-level element (as opposed to inline markup).
/// Step 2c emits a block separator at the start and end of each of these.
/// The match is exhaustive (pulldown-cmark's `Tag` isn't `#[non_exhaustive]`),
/// so a variant added by a dependency upgrade fails to compile here until it's
/// classified, rather than silently becoming a block.
pub(crate) fn is_block_tag(tag: &Tag) -> bool {
    match tag {
        Tag::Emphasis
        | Tag::Strong
        | Tag::Strikethrough
        | Tag::Superscript
        | Tag::Subscript
        | Tag::Link { .. }
        | Tag::Image { .. } => false,
        Tag::Paragraph
        | Tag::Heading { .. }
        | Tag::BlockQuote(_)
        | Tag::CodeBlock(_)
        | Tag::HtmlBlock
        | Tag::List(_)
        | Tag::Item
        | Tag::FootnoteDefinition(_)
        | Tag::DefinitionList
        | Tag::DefinitionListTitle
        | Tag::DefinitionListDefinition
        | Tag::Table(_)
        | Tag::TableHead
        | Tag::TableRow
        | Tag::TableCell
        | Tag::MetadataBlock(_) => true,
    }
}

/// Like [`is_block_tag`], for the matching end event.
pub(crate) fn is_block_tag_end(tag: &TagEnd) -> bool {
    match tag {
        TagEnd::Emphasis
        | TagEnd::Strong
        | TagEnd::Strikethrough
        | TagEnd::Superscript
        | TagEnd::Subscript
        | TagEnd::Link
        | TagEnd::Image => false,
        TagEnd::Paragraph
        | TagEnd::Heading(_)
        | TagEnd::BlockQuote(_)
        | TagEnd::CodeBlock
        | TagEnd::HtmlBlock
        | TagEnd::List(_)
        | TagEnd::Item
        | TagEnd::FootnoteDefinition
        | TagEnd::DefinitionList
        | TagEnd::DefinitionListTitle
        | TagEnd::DefinitionListDefinition
        | TagEnd::Table
        | TagEnd::TableHead
        | TagEnd::TableRow
        | TagEnd::TableCell
        | TagEnd::MetadataBlock(_) => true,
    }
}

/// Render `source` Markdown down to the same whitespace-normalized plain text
/// a Markdown renderer would display (stripping inline emphasis/strong/code/
/// link/image syntax and heading/list markers), tracking a byte-offset map
/// from the normalized output back to `source`.
///
/// Adjacent leaf blocks (paragraphs, headings, list items, code blocks, table
/// cells, ...) are separated by a single space, per spec §14.2c. Without it,
/// `"Para one:\n\n- Item A\n- Item B"` would render as `"Para one:Item AItem B"`
/// and an anchor spanning those blocks would never match. The separator is
/// emitted at the start and end of every block-level element; whitespace
/// normalization collapses the duplicates that nesting produces. It maps to
/// the end of the last source text that contributed output, so a match that
/// ends at a block's last character doesn't swallow the block's trailing
/// newline (or the next block's markers).
///
/// Image alt text is omitted: anchors are captured from the rendered DOM via
/// `window.getSelection().toString()` (see `DocumentView.svelte`'s
/// `buildSelectionState`), which never includes `<img>` alt text.
///
/// Matches the UI's `markdownToPlainText` (`ui/src/lib/anchor.ts`), which
/// emits a space after each leaf block and joins table cells with a space,
/// composed with whitespace normalization, so DOM-captured anchors can be
/// matched against raw Markdown source that differs by inline syntax, hard
/// line-wraps, and block boundaries in a single pass. Known divergences:
/// - Footnote markers/definitions aren't specially handled here
///   (`ENABLE_FOOTNOTES` isn't enabled), whereas the UI's `remark-gfm` does
///   parse footnotes.
/// - Raw HTML (`Event::Html`/`Event::InlineHtml`) contributes no text here;
///   the UI strips the tags and keeps the visible text.
///
/// The footnote and HTML gaps degrade to a safe step-2c miss that falls through to
/// step 4 fuzzy search, not a wrong match.
fn markdown_plaintext_ws_map(source: &str) -> (String, Vec<PlainTextMapEntry>) {
    #[cfg(test)]
    tests::MARKDOWN_PLAINTEXT_RENDER_COUNT.with(|c| c.set(c.get() + 1));

    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_GFM);

    let mut out = String::with_capacity(source.len());
    let mut map: Vec<PlainTextMapEntry> = Vec::new();
    let mut prev_was_space = false;
    // Tracks the end of the last event that contributed output, so the final
    // sentinel maps to the true end of rendered content rather than
    // `source.len()` — trailing raw Markdown after the last Text/Code/Break
    // event (e.g. a closing paragraph's final newline) contributes no output
    // and must not be folded into a match that ends at the last output char.
    let mut last_end = 0usize;
    // Nesting depth of `Tag::Image`; text inside an image is its alt text.
    let mut image_depth = 0usize;

    for (event, range) in Parser::new_ext(source, opts).into_offset_iter() {
        let is_code = matches!(event, Event::Code(_));
        match event {
            Event::Start(Tag::Image { .. }) => image_depth += 1,
            Event::End(TagEnd::Image) => image_depth = image_depth.saturating_sub(1),
            Event::Text(_) | Event::Code(_) if image_depth > 0 => {}
            Event::Text(text) | Event::Code(text) => {
                // Source byte range of each character of `text`; see
                // `align_event_text`. Falls back to the whole event range for
                // every character (e.g. an entity like `&amp;`), so a span
                // never starts or ends inside source that produced a
                // character it doesn't map exactly to.
                let spans = align_event_text(&text, source, range.clone(), is_code);
                for (i, ch) in text.chars().enumerate() {
                    let src = spans
                        .as_ref()
                        .map_or_else(|| range.clone(), |spans| spans[i].clone());
                    push_ws_normalized_char(&mut out, &mut map, &mut prev_was_space, ch, src);
                }
                last_end = spans
                    .as_ref()
                    .and_then(|spans| spans.last())
                    .map_or(range.end, |last| last.end);
            }
            Event::SoftBreak | Event::HardBreak if image_depth > 0 => {}
            Event::SoftBreak | Event::HardBreak => {
                let at = range.start;
                push_ws_normalized_char(&mut out, &mut map, &mut prev_was_space, ' ', at..at);
                last_end = range.end;
            }
            Event::Start(ref tag) if is_block_tag(tag) => {
                push_block_separator(&mut out, &mut map, &mut prev_was_space, last_end);
            }
            Event::End(ref tag) if is_block_tag_end(tag) => {
                push_block_separator(&mut out, &mut map, &mut prev_was_space, last_end);
            }
            Event::Rule => {
                push_block_separator(&mut out, &mut map, &mut prev_was_space, last_end);
            }
            _ => {}
        }
    }
    map.push((out.len(), last_end, last_end));
    (out, map)
}

/// Source byte range of each character of a Text or Code event's `text`
/// within `source[range]`, or `None` if they can't be aligned one-to-one.
///
/// Text is aligned only when it is exactly its source slice; anything else
/// (an entity such as `&acE;`, whose decoding may even have the same byte
/// length) returns `None`. A code span's range includes its backtick
/// delimiters and possibly one stripped padding space on each side, each
/// `\r`/`\n` of a line ending becomes a space, and a container's line prefix
/// (`> `, list indentation) after a line ending is dropped, so it's aligned
/// character by character inside the delimiters.
fn align_event_text(
    text: &str,
    source: &str,
    range: std::ops::Range<usize>,
    is_code: bool,
) -> Option<Vec<std::ops::Range<usize>>> {
    let slice = &source[range.clone()];
    if !is_code {
        return (slice == text).then(|| {
            text.char_indices()
                .map(|(i, ch)| range.start + i..range.start + i + ch.len_utf8())
                .collect()
        });
    }
    let ticks = slice.bytes().take_while(|&b| b == b'`').count();
    // The closing delimiter is the same length as the opening one.
    let inner = range.start + ticks..range.end.saturating_sub(ticks).max(range.start + ticks);
    let align_from = |start: usize| -> Option<Vec<std::ops::Range<usize>>> {
        let mut spans: Vec<std::ops::Range<usize>> = Vec::with_capacity(text.len());
        let mut j = start;
        // Just past a line ending, where a container's line prefix (`> `, a
        // list item's indentation) may have been dropped from the event text.
        let mut after_line_end = false;
        for ch in text.chars() {
            if after_line_end && !source[j..inner.end].starts_with(ch) {
                let skip = source[j..inner.end]
                    .bytes()
                    .take_while(|&b| matches!(b, b' ' | b'\t' | b'>'))
                    .count();
                // Attach the dropped prefix to the line ending before it.
                if let Some(prev) = spans.last_mut() {
                    prev.end += skip;
                }
                j += skip;
            }
            let rest = &source[j..inner.end];
            // Each `\r` and `\n` of a line ending becomes one space.
            let line_end = ch == ' ' && (rest.starts_with('\n') || rest.starts_with('\r'));
            if !line_end && !rest.starts_with(ch) {
                return None;
            }
            after_line_end = line_end;
            spans.push(j..j + ch.len_utf8());
            j += ch.len_utf8();
        }
        Some(spans)
    };
    // pulldown-cmark strips one padding space (or line ending) from each side
    // of `` ` a ` ``, so retry past a leading one.
    align_from(inner.start).or_else(|| {
        let content = &source[inner.clone()];
        let pad = if content.starts_with("\r\n") {
            2
        } else if content.starts_with(' ') || content.starts_with('\n') {
            1
        } else {
            return None;
        };
        align_from(inner.start + pad)
    })
}

/// Push the step-2c block separator (a single space), unless nothing has been
/// rendered yet, so the render doesn't start with a separator. (A leading
/// space can still come from a whitespace-only Text event; it's harmless.)
fn push_block_separator(
    out: &mut String,
    map: &mut Vec<PlainTextMapEntry>,
    prev_was_space: &mut bool,
    last_end: usize,
) {
    if !out.is_empty() {
        push_ws_normalized_char(out, map, prev_was_space, ' ', last_end..last_end);
    }
}

/// Find occurrences of `needle` in `haystack` treating runs of whitespace
/// (including hard line-wraps) as equivalent, returning byte ranges in `haystack`.
///
/// Used as a fallback when an exact match fails: anchors captured against
/// rendered (unwrapped) text should still resolve against hard-wrapped Markdown
/// sources, both when re-anchoring comments/suggestions and when applying a
/// suggestion's replacement text.
pub fn find_ws_insensitive_matches(haystack: &str, needle: &str) -> Vec<std::ops::Range<usize>> {
    ws_insensitive_matches(haystack, needle, usize::MAX)
}

/// The first `limit` of [`find_ws_insensitive_matches`].
fn ws_insensitive_matches(
    haystack: &str,
    needle: &str,
    limit: usize,
) -> Vec<std::ops::Range<usize>> {
    let normalized_needle = normalize_ws(needle);
    if normalized_needle.trim().is_empty() {
        return Vec::new();
    }
    let (normalized_haystack, map) = normalize_ws_with_map(haystack);
    // Overlapping occurrences count: `"a a"` occurs twice in `"a\na\na"`, and
    // callers use the count to decide whether a match is unique.
    find_all_overlapping(&normalized_haystack, &normalized_needle, limit)
        .into_iter()
        .map(|pos| {
            let start = map_ws_offset(&map, pos);
            let end = map_ws_offset(&map, pos + normalized_needle.len());
            start..end
        })
        .collect()
}

/// Find all byte-exact occurrences of `needle` in `haystack`, returning USV offsets.
fn find_all_exact(haystack: &str, needle: &str) -> Vec<usize> {
    occurrences(haystack, needle).map(|(_, usv)| usv).collect()
}

/// Shortest candidate window, in USVs, that is compared on the common overlap
/// when a document boundary cuts it short (Section 14.3). Below this, a couple
/// of matching characters would count as a full match.
const MIN_CONTEXT_OVERLAP: usize = 8;

/// How many USVs of the stored context to compare with a candidate window of
/// `window_len` USVs: as many as the window has, or all of them when the window
/// is cut below [`MIN_CONTEXT_OVERLAP`], so the missing text lowers the score.
fn stored_context_len(stored_len: usize, window_len: usize) -> usize {
    if window_len < MIN_CONTEXT_OVERLAP {
        stored_len
    } else {
        window_len
    }
}

/// Step 3 context score of the exact match at `[start, end)` (Section 14.3).
///
/// A side whose stored context is empty drops out and the other side takes its
/// weight; with neither side, only position is left.
fn step3_score(
    prefix: &[char],
    suffix: &[char],
    anchor_start: usize,
    new_chars: &[char],
    start: usize,
    end: usize,
) -> f64 {
    let prefix_sim = (!prefix.is_empty()).then(|| {
        let window_len = prefix.len().min(start);
        let stored_len = stored_context_len(prefix.len(), window_len);
        // Keep the USVs next to the anchor: the end of the prefix.
        let stored: String = prefix[prefix.len() - stored_len..].iter().collect();
        similarity(&stored, &extract_prefix_n(new_chars, start, window_len))
    });
    let suffix_sim = (!suffix.is_empty()).then(|| {
        let window_len = suffix.len().min(new_chars.len() - end);
        let stored_len = stored_context_len(suffix.len(), window_len);
        let stored: String = suffix[..stored_len].iter().collect();
        similarity(&stored, &extract_suffix_n(new_chars, end, window_len))
    });

    let context = match (prefix_sim, suffix_sim) {
        (Some(p), Some(s)) => p * 0.4 + s * 0.4,
        (Some(only), None) | (None, Some(only)) => only * 0.8,
        (None, None) => 0.0,
    };
    // The document contains the match, so its length is non-zero.
    let dist = anchor_start.abs_diff(start) as f64;
    let position_proximity = (1.0 - dist / new_chars.len() as f64).max(0.0);
    context + position_proximity * 0.2
}

/// Step 3: Score multiple exact matches by context similarity (Section 14.3).
/// `in_place` is whether one of them is where the anchor was.
fn step3_context_scored(
    anchor: &Anchor,
    context: &StoredContext,
    new: &NewText,
    new_rev: &str,
    occurrences: &[usize],
    in_place: bool,
) -> ReanchorResult {
    let new_chars = &new.chars[..];
    let exact_len = anchor.exact.chars().count();
    let prefix: Vec<char> = anchor.prefix.chars().collect();
    let suffix: Vec<char> = anchor.suffix.chars().collect();

    let scored: Vec<(f64, usize)> = occurrences
        .iter()
        .map(|&start| {
            let end = start + exact_len;
            let score = step3_score(&prefix, &suffix, anchor.start, new_chars, start, end);
            (score, start)
        })
        .collect();
    // Tie-breaking per Section 14.6
    let better = |best: (f64, usize), other: (f64, usize)| {
        let wins = other.0 > best.0
            || (other.0 == best.0 && is_better_tiebreak(anchor.start, other.1, best.1));
        if wins {
            other
        } else {
            best
        }
    };
    // An anchor stored without any context has nothing to fail on: the exact
    // text matched, so the nearest occurrence is accepted without a threshold.
    let has_context = !prefix.is_empty() || !suffix.is_empty();
    let enough = |&(score, _): &(f64, usize)| !has_context || score >= 0.7;
    let place = |start: usize, doubtful: bool| {
        let span = (start, start + exact_len);
        placed(new_chars, new_rev, span, anchor.exact.clone(), doubtful)
    };

    let best = scored.iter().copied().reduce(better).filter(enough);
    let Some((_, start)) = best else {
        // The text is still where it was, though nothing around it is.
        if in_place {
            return place(anchor.start, true);
        }
        // Per spec Section 14.3: ORPHANED preserves original anchor
        return ReanchorResult {
            state: AnchorState::Orphaned,
            anchor: anchor.clone(),
        };
    };
    let fit = |start: usize| context.fit(new, start, start + exact_len);
    if !fit(start).is_doubtful() {
        return place(start, false);
    }
    // Other text may only look like the anchored text, such as part of a longer
    // word nearby, while that is unchanged elsewhere.
    let unchanged = scored
        .iter()
        .copied()
        .filter(enough)
        .filter(|candidate| {
            let fit = fit(candidate.1);
            fit.is_unchanged() && !fit.is_doubtful()
        })
        .reduce(better);
    match unchanged {
        Some((_, start)) => place(start, false),
        None => place(start, true),
    }
}

/// Tie-breaking: prefer closest to A.start, then smallest start offset (Section 14.6).
fn is_better_tiebreak(orig_start: usize, candidate: usize, current_best: usize) -> bool {
    let cand_dist = orig_start.abs_diff(candidate);
    let best_dist = orig_start.abs_diff(current_best);
    if cand_dist < best_dist {
        return true;
    }
    if cand_dist == best_dist && candidate < current_best {
        return true;
    }
    false
}

/// Which candidate scan [`step4_fuzzy_search`] uses. Both return the same result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step4Scan {
    /// [`PrefixLevenshtein`] once per start offset: `window × max_len × ceil(m / 64)`
    /// word steps, whatever the similarity.
    BitParallel,
    /// One [`bounded_levenshtein`] per (offset, length), banded by the best
    /// similarity so far (seeded with the on-position candidate). Cheap when that
    /// band is narrow, e.g. a long anchor that barely changed.
    Banded,
}

/// Cap on [`PrefixLevenshtein`]'s mask table (`distinct chars × ceil(m / 64)`
/// words, 8 bytes each): 32 MiB. Larger anchors use the banded scan.
const MAX_PEQ_WORDS: u128 = 1 << 22;

/// Step 4: Fuzzy search within a ±500 USV window (Section 14.4).
///
/// Scores every candidate span `new_chars[i..i + l]` with
/// `window_start <= i`, `i + l <= window_end` and `min_len <= l <= max_len`,
/// and keeps the best by similarity, then the Section 14.6 tie-break. The
/// tie-break orders any two distinct candidates strictly, so the winner doesn't
/// depend on the order candidates are visited in, and either [`Step4Scan`]
/// gives the same answer.
fn step4_fuzzy_search(
    anchor: &Anchor,
    new_chars: &[char],
    new_rev: &str,
    exact_chars: &[char],
) -> ReanchorResult {
    step4_fuzzy_search_with(anchor, new_chars, new_rev, exact_chars, None)
}

/// [`step4_fuzzy_search`], with the scan chosen by estimated cost unless
/// `force` names one (tests use that to check both scans).
fn step4_fuzzy_search_with(
    anchor: &Anchor,
    new_chars: &[char],
    new_rev: &str,
    exact_chars: &[char],
    force: Option<Step4Scan>,
) -> ReanchorResult {
    let exact_len = exact_chars.len();
    let doc_len = new_chars.len();

    let window_start = anchor.start.saturating_sub(500);
    let window_end = std::cmp::min(doc_len, anchor.start.saturating_add(exact_len + 500));

    let min_len = ((exact_len as f64 * 0.8).floor()) as usize;
    let max_len = ((exact_len as f64 * 1.2).ceil()) as usize;

    // Ensure we have valid length bounds
    let min_len = std::cmp::max(min_len, 1);

    // Empty anchors are resolved by `reanchor_zero_length` before step 4. A
    // window shorter than `min_len` has no candidates at all.
    if exact_len == 0 || window_start >= window_end || window_end - window_start < min_len {
        return ReanchorResult {
            state: AnchorState::Orphaned,
            anchor: anchor.clone(),
        };
    }

    let window = Step4Window {
        start: window_start,
        end: window_end,
        min_len,
        max_len,
    };
    let mut scratch = LevenshteinScratch::default();
    let seed = step4_seed(anchor, new_chars, exact_chars, &window, &mut scratch);
    let scan = force.unwrap_or_else(|| choose_step4_scan(exact_chars, &window, seed));
    #[cfg(test)]
    tests::LAST_STEP4_SCAN.with(|s| s.set(Some(scan)));
    let best = match scan {
        Step4Scan::BitParallel => step4_scan_bit_parallel(anchor, new_chars, exact_chars, &window),
        Step4Scan::Banded => {
            step4_scan_banded(anchor, new_chars, exact_chars, &window, seed, &mut scratch)
        }
    };

    let Some((best_sim, best_start, best_len)) = best.filter(|&(sim, _, _)| sim >= 0.80) else {
        return ReanchorResult {
            state: AnchorState::Orphaned,
            anchor: anchor.clone(),
        };
    };

    let state = if best_sim >= 0.92 {
        AnchorState::Attached
    } else {
        AnchorState::Stale
    };

    let end = best_start + best_len;
    ReanchorResult {
        state,
        anchor: Anchor {
            rev: new_rev.to_string(),
            start: best_start,
            end,
            exact: new_chars[best_start..end].iter().collect(),
            prefix: extract_prefix(new_chars, best_start),
            suffix: extract_suffix(new_chars, end),
        },
    }
}

/// Step 4's candidate bounds: start offsets in `start..end`, with
/// `min_len <= l <= max_len` and `i + l <= end`.
struct Step4Window {
    start: usize,
    end: usize,
    min_len: usize,
    max_len: usize,
}

/// Similarity of the on-position candidate (the anchor's own offset and
/// length), if that candidate is in the window and scores at least 0.80.
///
/// A candidate below 0.80 can't affect the result (step 4 orphans unless
/// something reaches 0.80), so the distance is computed with a band that starts
/// narrow and widens up to the 0.80 limit. A barely changed long anchor costs
/// `O(m × distance)` instead of `O(m²)`.
fn step4_seed(
    anchor: &Anchor,
    new_chars: &[char],
    exact_chars: &[char],
    window: &Step4Window,
    scratch: &mut LevenshteinScratch,
) -> Option<f64> {
    let m = exact_chars.len();
    if m < window.min_len
        || m > window.max_len
        || anchor.start < window.start
        || anchor.start.saturating_add(m) > window.end
    {
        return None;
    }
    let candidate = &new_chars[anchor.start..anchor.start + m];
    // Same bound `similarity_chars_bounded` uses for `floor_sim = 0.80`.
    let cap = ((m as f64) * (1.0 - 0.80) + 1e-9).floor() as usize;
    let mut k = cap.min(8);
    loop {
        if let Some(dist) = bounded_levenshtein(exact_chars, candidate, k, scratch) {
            return Some(1.0 - (dist as f64 / m as f64));
        }
        if k >= cap {
            return None;
        }
        k = (k * 4).max(1).min(cap);
    }
}

/// Pick the cheaper exact scan, estimated from the band the seed allows.
fn choose_step4_scan(exact_chars: &[char], window: &Step4Window, seed: Option<f64>) -> Step4Scan {
    let m = exact_chars.len() as u128;
    let words = m.div_ceil(64);
    let distinct = exact_chars
        .iter()
        .collect::<std::collections::HashSet<_>>()
        .len() as u128;
    if (distinct + 1) * words > MAX_PEQ_WORDS {
        // Only very long anchors with thousands of distinct chars get here.
        // Without a good seed the banded scan is slow for them too, as it was
        // before the bit-parallel scan, but it doesn't need the mask table's memory.
        return Step4Scan::Banded;
    }
    let offsets = (window.end - window.start) as u128;
    let floor_sim = seed.unwrap_or(0.80).max(0.80);
    // Widest band any candidate gets, as in `similarity_chars_bounded`.
    let k = ((window.max_len as f64) * (1.0 - floor_sim) + 1e-9).floor() as u128;
    let band = 2 * k + 1;
    let banded_cost = offsets * band * band * m;
    let bit_parallel_cost = offsets * window.max_len as u128 * words;
    if banded_cost < bit_parallel_cost {
        Step4Scan::Banded
    } else {
        Step4Scan::BitParallel
    }
}

/// Tracks step 4's best candidate as `(sim, start, len)`.
struct Step4Best<'a> {
    anchor_start: usize,
    new_chars: &'a [char],
    best: Option<(f64, usize, usize)>,
}

impl Step4Best<'_> {
    fn offer(&mut self, sim: f64, i: usize, l: usize) {
        let is_better = match self.best {
            None => true,
            // Tie-breaking per Section 14.6
            Some((best_sim, best_start, best_len)) => {
                sim > best_sim
                    || (sim == best_sim
                        && is_better_fuzzy_tiebreak_chars(
                            self.anchor_start,
                            i,
                            best_start,
                            &self.new_chars[i..i + l],
                            &self.new_chars[best_start..best_start + best_len],
                        ))
            }
        };
        if is_better {
            self.best = Some((sim, i, l));
        }
    }

    fn best_sim(&self) -> f64 {
        self.best.map_or(f64::NEG_INFINITY, |(sim, _, _)| sim)
    }
}

/// Every candidate's exact similarity, one bit-parallel pass per start offset.
fn step4_scan_bit_parallel(
    anchor: &Anchor,
    new_chars: &[char],
    exact_chars: &[char],
    window: &Step4Window,
) -> Option<(f64, usize, usize)> {
    let exact_len = exact_chars.len();
    let mut best = Step4Best {
        anchor_start: anchor.start,
        new_chars,
        best: None,
    };
    let mut lev = PrefixLevenshtein::new(exact_chars);
    let window_classes: Vec<usize> = new_chars[window.start..window.end]
        .iter()
        .map(|&c| lev.class_of(c))
        .collect();

    for i in window.start..window.end {
        let text_end = std::cmp::min(window.end, i.saturating_add(window.max_len));
        if text_end - i < window.min_len {
            // Later offsets only have less room left in the window.
            break;
        }
        lev.for_each_prefix(
            &window_classes[i - window.start..text_end - window.start],
            |l, dist| {
                if l >= window.min_len {
                    let sim = 1.0 - (dist as f64 / std::cmp::max(exact_len, l) as f64);
                    best.offer(sim, i, l);
                }
            },
        );
    }
    best.best
}

/// The original scan: one banded distance per (offset, length), pruned against
/// `max(best so far, 0.80)`. Pruned candidates score below that floor, so they
/// can neither win nor change an orphaned result.
fn step4_scan_banded(
    anchor: &Anchor,
    new_chars: &[char],
    exact_chars: &[char],
    window: &Step4Window,
    seed: Option<f64>,
    scratch: &mut LevenshteinScratch,
) -> Option<(f64, usize, usize)> {
    let exact_len = exact_chars.len();
    let mut best = Step4Best {
        anchor_start: anchor.start,
        new_chars,
        best: seed.map(|sim| (sim, anchor.start, exact_len)),
    };
    for l in window.min_len..=window.max_len {
        if l > window.end - window.start {
            continue;
        }
        for i in window.start..=(window.end - l) {
            // Already scored as the seed.
            if seed.is_some() && l == exact_len && i == anchor.start {
                continue;
            }
            let floor_sim = best.best_sim().max(0.80);
            let sim =
                similarity_chars_bounded(exact_chars, &new_chars[i..i + l], floor_sim, scratch);
            if sim.is_finite() {
                best.offer(sim, i, l);
            }
        }
    }
    best.best
}

/// Fuzzy tie-breaking: closest to A.start, then smallest offset, then lexicographic (Section 14.6).
///
/// Lexicographic order is compared over Unicode scalar values, which matches
/// byte-wise UTF-8 comparison of the same text since UTF-8 preserves codepoint order.
fn is_better_fuzzy_tiebreak_chars(
    orig_start: usize,
    candidate: usize,
    current_best: usize,
    candidate_text: &[char],
    best_text: &[char],
) -> bool {
    let cand_dist = orig_start.abs_diff(candidate);
    let best_dist = orig_start.abs_diff(current_best);
    if cand_dist < best_dist {
        return true;
    }
    if cand_dist > best_dist {
        return false;
    }
    if candidate < current_best {
        return true;
    }
    if candidate > current_best {
        return false;
    }
    candidate_text < best_text
}

/// Whether the context of `stored` no longer fits where its text still is, so that `now`,
/// the anchor made there, has to replace it (Section 14.9). Otherwise, edits near a comment
/// would add up over commits, until nothing that is stored fits.
fn is_context_outdated(stored: &Anchor, now: &Anchor, new: &NewText) -> bool {
    // The same context again wouldn't fit any better.
    (&stored.prefix, &stored.suffix) != (&now.prefix, &now.suffix)
        && !StoredContext::new(stored)
            .fit(new, now.start, now.end)
            .is_unchanged()
}

/// Whether `now`, where the STALE anchor `stored` would be ATTACHED again, may be another
/// copy of its text: it is elsewhere, and the text is in `new` several times
/// (Section 14.9). Copies within words count too: the edit that made the anchor STALE may
/// have made its text a part of one.
fn is_maybe_other_copy(stored: &Anchor, now: &ReanchorResult, new: &NewText) -> bool {
    now.state == AnchorState::Attached
        && (now.anchor.start, now.anchor.end) != (stored.start, stored.end)
        && new.has_copies_of(&stored.exact)
}

/// Re-anchor the STALE anchor `stored`, whose text is in `new` several times, to its old
/// offsets only (Section 14.9). Steps 1 to 4 can miss that its text is still there: if it
/// has markup that isn't in the quote, Step 4 takes the most similar span, which can be a
/// little shorter, and Step 2 takes a copy without markup.
fn reanchor_in_place(stored: &Anchor, new: &NewText, new_rev: &str) -> ReanchorResult {
    let (start, end) = (stored.start, stored.end);
    if !new.renders_to(start, end, &stored.exact) {
        return ReanchorResult {
            state: AnchorState::Stale,
            anchor: stored.clone(),
        };
    }
    let fit = StoredContext::new(stored).fit(new, start, end);
    let is_doubtful = fit.is_doubtful() && !fit.is_unchanged();
    let exact = stored.exact.clone();
    placed(&new.chars, new_rev, (start, end), exact, is_doubtful)
}

/// Re-anchor all comments and suggestions in the store against new content.
/// Returns the records to append to comments.jsonl for those whose stored anchor or
/// state changes (Section 14.9). Nothing else in a record does, `last_modified` included:
/// a newer one could win over someone's edit in a sync.
///
/// This is for one new revision, whose only parent is the one they were re-anchored to
/// before. For several, or a merge, see [`crate::follow`].
pub fn reanchor_all_comments(
    comments: &[serde_json::Value],
    new_content: &str,
    new_rev: &str,
) -> Vec<(serde_json::Value, AnchorState)> {
    // Shared across every anchor in this batch: the step-2c Markdown render and the
    // tables are identical for every anchor since they all reanchor against the
    // same `new_content`, so compute them at most once per call. Often, there is
    // nothing to re-anchor, and then the text isn't even decoded.
    let new = LazyCell::new(|| NewText::new(new_content));

    let mut updates = Vec::new();
    for obj in comments {
        if let Some(anchor) = open_anchor(obj).filter(|anchor| anchor.rev != new_rev) {
            updates.extend(reanchor_record(obj, &anchor, &new, new_rev));
        }
    }
    updates
}

/// The anchor of an active comment or a pending suggestion. `None` for others, which aren't
/// re-anchored, and for a document-level comment or a reply, which have no anchor. One that
/// is malformed is skipped with a warning.
pub(crate) fn open_anchor(obj: &serde_json::Value) -> Option<Anchor> {
    let is_open = obj["type"] == "comment" && obj["status"] == "active"
        || obj["type"] == "suggestion" && obj["status"] == "pending";
    let anchor = obj.get("anchor").filter(|a| is_open && !a.is_null())?;
    match Anchor::deserialize(anchor) {
        Ok(anchor) => Some(anchor),
        Err(e) => {
            let field = |name: &str| obj[name].as_str().unwrap_or("?");
            eprintln!(
                "warning: skipping malformed anchor on {} ({}): {}",
                field("type"),
                field("id"),
                e
            );
            None
        }
    }
}

/// Re-anchor the comment or suggestion `obj`, whose [`open_anchor`] is `anchor`, to `new`,
/// the text of `new_rev`. `None` if nothing changes in the record.
pub(crate) fn reanchor_record(
    obj: &serde_json::Value,
    anchor: &Anchor,
    new: &NewText,
    new_rev: &str,
) -> Option<(serde_json::Value, AnchorState)> {
    let prev_state = obj
        .get("anchor_state")
        .and_then(|v| v.as_str())
        .unwrap_or("attached");
    let mut result = reanchor_to(anchor, new, new_rev);
    if prev_state == "stale" && is_maybe_other_copy(anchor, &result, new) {
        result = reanchor_in_place(anchor, new, new_rev);
    }

    // A suggestion's replacement was written for the text it anchors, so it
    // can only follow that text, not an edited version of it: a fuzzy match
    // (step 4) or a Markdown-normalized one (step 2c) lands on a span whose
    // text differs, and applying the replacement there would splice it over
    // an approximate range, leaving part of the edited text behind or
    // reverting the edit. So it is STALE (spec §16.2: never applied).
    // Whitespace-only differences (re-wrapping, found by step 2b) don't
    // count as a text change.
    let is_on_changed_text = obj["type"] == "suggestion"
        && result.state != AnchorState::Orphaned
        && !span_matches_ignoring_ws(new.text, &result.anchor, &anchor.exact);
    // What is STALE keeps its original anchor, as if ORPHANED (spec §14.9). The match
    // may be other text: with the context there, it would be ATTACHED to that on
    // the next commit. With its own, it is only when its text is found again, and if
    // that is there several times, only where it was.
    if is_on_changed_text || result.state == AnchorState::Stale {
        result = ReanchorResult {
            state: AnchorState::Stale,
            anchor: anchor.clone(),
        };
    }

    // Skip writing a comment if its anchor position/text is unchanged, its state
    // is still ATTACHED, and its context still fits (spec §14.9). Trade-off: the
    // anchor's `rev` field stays at the old revision, so it will be re-processed
    // on every subsequent commit. This avoids
    // unbounded comments.jsonl growth (O(commits × active_comments) records) at the
    // cost of O(comments) re-anchoring work per commit when nothing moved.
    //
    // Pending suggestions are always written: `suggest apply` requires
    // `anchor.rev` to equal HEAD (spec §16.2), so leaving it behind would make
    // an untouched suggestion unappliable. Callers skip an `anchor.rev == new_rev`,
    // which keeps this idempotent: each suggestion is rewritten at most once
    // per revision.
    let position_unchanged = result.anchor.start == anchor.start
        && result.anchor.end == anchor.end
        && result.anchor.exact == anchor.exact;
    if obj["type"] == "comment"
        && result.state == AnchorState::Attached
        && position_unchanged
        && prev_state == "attached"
        && !is_context_outdated(anchor, &result.anchor, new)
    {
        return None;
    }

    let mut updated_obj = obj.clone();
    updated_obj["anchor"] = serde_json::to_value(&result.anchor).unwrap();
    updated_obj["anchor_state"] = serde_json::Value::String(match result.state {
        AnchorState::Attached => "attached".to_string(),
        AnchorState::Stale => "stale".to_string(),
        AnchorState::Orphaned => "orphaned".to_string(),
    });

    // An already-orphaned anchor keeps its old `rev`, so it is re-processed
    // on every call; skip rewriting it when nothing changed.
    if updated_obj == *obj {
        return None;
    }

    Some((updated_obj, result.state))
}

/// Find the text span of `anchor.exact` in `content`, using prefix/suffix for disambiguation.
/// If several matches have that context, the one nearest `anchor.start` is taken (the earlier
/// one in a tie), which is the anchored one when `content` is what the anchor was made for.
///
/// Returns `(start, end)` **byte** offsets into `content`, or `None` if not found. Note that
/// `Anchor.start`/`Anchor.end` are USV offsets; these byte offsets are suitable for slicing
/// `content` directly. Because `anchor.exact` is always a sequence of complete Unicode scalar
/// values (no split codepoints), the returned offsets always fall on valid UTF-8 codepoint
/// boundaries, so `&content[start..end]` is safe.
pub fn find_anchor_in_content(content: &str, anchor: &Anchor) -> Option<(usize, usize)> {
    // Usually it is where the anchor says, and there is no need to look further.
    if let Some(at) = anchored_span(content, anchor) {
        return Some((at.start, at.end));
    }
    context_matches(content, anchor)
        .min_by_key(|&(_, usv_start)| usv_start.abs_diff(anchor.start))
        .map(|(start, _)| (start, start + anchor.exact.len()))
}

/// [`AnchoredText::locate`], for a single anchor.
pub fn locate_anchored_text(
    text: &str,
    raw: &str,
    committed: Option<&str>,
    anchor: &Anchor,
) -> Result<Option<std::ops::Range<usize>>, UnsureAnchor> {
    AnchoredText::new(text, raw, committed).locate(anchor)
}

/// A document to find the text of anchors in. The versions of its text are
/// compared at most once, which can be slow.
pub struct AnchoredText<'a> {
    text: &'a str,
    raw: &'a str,
    committed: Option<&'a str>,
    from_raw: OnceCell<Vec<(usize, usize)>>,
    from_committed: OnceCell<LineEdits<'a>>,
}

impl<'a> AnchoredText<'a> {
    /// `committed` is the text of the anchors' revision, if there is one, and
    /// `text` is that or an edited version of it, canonicalized. `raw` is `text`
    /// as it is in the file. An anchor's offsets may be for `raw` instead of
    /// `committed`, as the editor makes anchors on the working copy but names
    /// `HEAD`. Pass an empty `raw` if they can't be.
    pub fn new(text: &'a str, raw: &'a str, committed: Option<&'a str>) -> Self {
        AnchoredText {
            text,
            raw,
            committed,
            from_raw: OnceCell::new(),
            from_committed: OnceCell::new(),
        }
    }

    /// Where the text at the byte range `span` of the committed text is in the
    /// document, as [`moved_span`](crate::edit::moved_span) finds it. `None` if it is
    /// empty or there is no committed text.
    pub fn moved_from_committed(
        &self,
        span: std::ops::Range<usize>,
    ) -> Option<std::ops::Range<usize>> {
        let committed = self.committed.filter(|_| !span.is_empty())?;
        self.from_committed
            .get_or_init(|| LineEdits::new(committed, self.text))
            .moved_span(span)
    }

    /// The byte range of the anchored text in the document, to replace it, or
    /// `None` if there is no such text. An error if it isn't certain that it is
    /// the text the anchor was made for: that is never guessed.
    ///
    /// If the document was edited, the anchored text must be unique, ignoring
    /// whitespace, before and after, and the edits must have kept it
    /// ([`moved_span`](crate::edit::moved_span)). If the anchor was made on
    /// uncommitted text, its context must be unique instead, and if its offsets still
    /// fit `raw`, they decide which text it is. If that text is gone,
    /// text like it that was committed is never certain to be it: a copy of a
    /// paragraph has the same context as the paragraph. That includes an anchor made on
    /// a file with nothing uncommitted, if its offsets differed from the committed ones
    /// by other than a byte order mark or CRLF at every line ending, such as by spaces
    /// at the ends of lines or CRLF at only some, and the text has moved since. Or if it
    /// had CRLF or a byte order mark and no longer does: to take such offsets anyway
    /// would take more copies for the original. But a
    /// copy that began where the original was committed can't be told from it.
    /// Not refused: if its context isn't committed either, and its offsets don't fit
    /// `raw`, the only text in the document with that context is taken, wherever it is.
    pub fn locate(&self, anchor: &Anchor) -> Result<Option<std::ops::Range<usize>>, UnsureAnchor> {
        let AnchoredText {
            text,
            raw,
            committed,
            ..
        } = *self;
        if anchor.exact.is_empty() {
            return Ok(None);
        }
        // Which text the offsets fit, going by the context too: the file may have
        // changed since the anchor was made on it.
        let has_context = !anchor.prefix.is_empty() || !anchor.suffix.is_empty();
        let in_committed = committed.and_then(|committed| made_on(committed, anchor));
        let in_raw = match anchored_span(raw, anchor) {
            // Not by comparing the two, which can take a line for a copy of it.
            Some(at) if raw != text => {
                let starts = self.from_raw.get_or_init(|| canonical_starts(raw));
                Some(canonical_span(raw, text, starts, at).ok_or(UnsureAnchor::Edited)?)
            }
            at => at,
        };
        // From here on, it is looked for in canonical text.
        let anchor = &in_canonical_form(anchor);

        let edited = committed != Some(text);
        // An anchor without context on one side ended there with its block. If there is
        // text now, such as another digit, it isn't what was anchored. Old anchors may
        // lack context altogether.
        let checked = |at: std::ops::Range<usize>| {
            let fits = if has_context || (edited && committed.is_some()) {
                keeps_block_edges(text, &at, anchor)
            } else {
                !cuts_word(text, &at)
            };
            if fits {
                Ok(Some(at))
            } else {
                Err(UnsureAnchor::Edited)
            }
        };
        let (at, mut committed_at) = match (in_committed, in_raw) {
            (Some(at), None) if !edited => return checked(at),
            (Some(at), Some(other)) if !edited => {
                return if at == other {
                    checked(at)
                } else {
                    Err(UnsureAnchor::Repeated)
                };
            }
            (None, Some(at)) if !edited => return checked(at),
            (None, at @ Some(_)) => (at, None),
            (Some(committed_at), at) => (at, Some(committed_at)),
            (None, None) => (None, None),
        };

        let mut fitting = context_matches(text, anchor);
        let only_fitting = match (fitting.next(), fitting.next()) {
            (Some((start, _)), None) => Some(start..start + anchor.exact.len()),
            _ => None,
        };
        if committed_at.is_none() && has_context {
            // Offsets that fit the file say that it was made on that, not on what was
            // committed.
            let before = committed.filter(|_| edited && at.is_none()).unwrap_or("");
            let mut fitting =
                context_matches(before, anchor).map(|(start, _)| start..start + anchor.exact.len());
            match (fitting.next(), fitting.next()) {
                (Some(at), None) if keeps_block_edges(before, &at, anchor) => {
                    committed_at = Some(at);
                }
                // Its offsets fit neither text, and it may have been any of these.
                (Some(_), Some(_)) => return Err(UnsureAnchor::Repeated),
                // It was made on uncommitted text that is gone. The text that has its
                // context now can be what that was a copy of.
                _ if !edited => {}
                // It was made on uncommitted text, so what was committed says nothing.
                _ => {
                    if let Some(only) = only_fitting {
                        // If the offsets lead elsewhere, this is a copy: canonicalization
                        // removed some of the context there, such as a space at the end of
                        // the line.
                        let at = at.unwrap_or(only);
                        if text[at.clone()] != anchor.exact {
                            return Err(UnsureAnchor::Edited);
                        }
                        return checked(at);
                    }
                }
            }
        }

        let matches = matches_up_to_two(text, &anchor.exact);
        let at = match (at, matches.as_slice()) {
            (_, []) => return Ok(None),
            (Some(at), [_]) => at,
            (None, [only]) => {
                // If it is committed elsewhere than at its offsets, the anchor was made
                // on uncommitted text that is gone, maybe a copy of this. Only the start
                // counts, as old anchors can differ from the text in whitespace.
                if let Some(committed) = committed {
                    if let [was] = matches_up_to_two(committed, &anchor.exact).as_slice() {
                        if !starts_at(committed, was.start, raw, anchor.start) {
                            return Err(UnsureAnchor::Edited);
                        }
                    }
                }
                // Without offsets, only its context says that this is where it was.
                // An edited document may have had others like it.
                let was_committed =
                    committed.is_none_or(|text| !matches_up_to_two(text, &anchor.exact).is_empty());
                if committed_at.is_none()
                    && (!has_context_at(text, only, anchor) || !(has_context || was_committed))
                {
                    return Err(UnsureAnchor::Edited);
                }
                only.clone()
            }
            (_, _) => return Err(UnsureAnchor::Repeated),
        };
        if let (true, Some(committed)) = (edited, committed) {
            let was = match matches_up_to_two(committed, &anchor.exact).as_slice() {
                [] => return checked(at),
                [only] => committed_at.clone().unwrap_or_else(|| only.clone()),
                _ => return Err(UnsureAnchor::Repeated),
            };
            let edits = self
                .from_committed
                .get_or_init(|| LineEdits::new(committed, text));
            if edits.moved_span(was) != Some(at.clone()) {
                return Err(UnsureAnchor::Edited);
            }
        }
        if committed_at.is_none() {
            return checked(at);
        }
        Ok(Some(at))
    }
}

/// Why [`locate_anchored_text`] can't tell where the anchored text is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UnsureAnchor {
    #[error("the anchored text is ambiguous: it occurs more than once")]
    Repeated,
    #[error("the document was edited, and text like the anchored text may be other text")]
    Edited,
}

/// Whether an anchor's offset `start` is for byte `at` of `committed`: as it is, or in
/// a file with that text and the byte order marks and CRLF line endings that `raw`,
/// an edited version of the file, has. If `raw` has any CRLF, all line endings are
/// taken to have been: an edit can add others.
fn starts_at(committed: &str, at: usize, raw: &str, start: usize) -> bool {
    let before = &committed[..at];
    let in_committed = before.chars().count();
    let marks = raw.chars().take_while(|c| *c == '\u{FEFF}').count();
    let returns = if raw.contains("\r\n") {
        before.matches('\n').count()
    } else {
        0
    };
    start == in_committed || start == in_committed + marks + returns
}

/// The start of `raw`, and of each line after one that isn't blank, with the byte
/// offset of each in the canonical form of `raw`. What is before such a line doesn't
/// change how the text from there on is canonicalized.
fn canonical_starts(raw: &str) -> Vec<(usize, usize)> {
    let mut starts = vec![(0, 0)];
    let (mut from, mut canonical_from, mut at) = (0, 0, 0);
    while let Some(len) = raw[at..].find(['\n', '\r']) {
        let (line, ending) = raw[at..].split_at(len);
        at += len + if ending.starts_with("\r\n") { 2 } else { 1 };
        // A line of only byte order marks can be blank in canonical form.
        let is_blank = line.chars().all(|c| c.is_whitespace() || c == '\u{FEFF}');
        if !is_blank {
            canonical_from += canonical_part(&raw[from..at], from == 0).len();
            from = at;
            starts.push((from, canonical_from));
        }
    }
    starts
}

/// The canonical form of `part`, a part of a text that has more after it. It is the
/// start of the text, or comes after a line that isn't blank.
fn canonical_part(part: &str, is_first: bool) -> String {
    // The start and the end of a text are canonicalized differently.
    let before = if is_first { "" } else { "x\n" };
    let mut canonical = canonicalize(&format!("{before}{part}x"));
    canonical.truncate(canonical.len() - "x\n".len());
    canonical.split_off(before.len())
}

/// Where the byte range `at` of `raw` is in `text`, its canonical form, given the
/// [`canonical_starts`] of `raw`. `None` if it begins or ends within what
/// canonicalization changes, such as a decomposed `é`, or if nothing is left of it.
/// Removed whitespace counts as the end of its line, after the two spaces of a hard line
/// break, and removed lines at the end of `raw` as the end of `text`.
fn canonical_span(
    raw: &str,
    text: &str,
    starts: &[(usize, usize)],
    at: std::ops::Range<usize>,
) -> Option<std::ops::Range<usize>> {
    let position = |at: usize, is_start: bool| {
        let (from, canonical_from) = starts[starts.partition_point(|&(raw, _)| raw <= at) - 1];
        let position_after = |before: &str| {
            let before = canonical_part(before, from == 0);
            let is_there = text.get(canonical_from..)?.starts_with(&before);
            is_there.then_some(canonical_from + before.len())
        };
        let before = &raw[from..at];
        let is_space = |c: char| c.is_whitespace() && !matches!(c, '\n' | '\r');
        let line = before.trim_end_matches(is_space);
        let rest = raw[at..].split(['\n', '\r']).next().unwrap_or("");
        let found = if line != before && rest.trim().is_empty() {
            // Of the whitespace at the end of a line, two spaces are kept or nothing.
            // Looking for `before` could find the next line's indentation instead.
            let is_break = format!("{}{rest}", &before[line.len()..]).ends_with("  ");
            let kept = if is_break { 2 } else { 0 };
            // Leave as many as there are outside the selection, on either side of it.
            let spaces = before[line.len()..].chars().count();
            let kept_before = if is_start {
                spaces.min(kept)
            } else {
                spaces.min(kept - rest.chars().count().min(kept))
            };
            position_after(line).map(|end| end + kept_before)
        } else {
            position_after(before)
        };
        found.or_else(|| raw[at..].trim().is_empty().then_some(text.len()))
    };
    let (start, end) = (position(at.start, true)?, position(at.end, false)?);
    (start < end).then_some(start..end)
}

/// `anchor` with its texts as they are in canonical text: with LF line endings and
/// composed characters. Its offsets are kept.
fn in_canonical_form(anchor: &Anchor) -> Anchor {
    let canonical = |text: &str| -> String {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        text.nfc().collect()
    };
    Anchor {
        exact: canonical(&anchor.exact),
        prefix: canonical(&anchor.prefix),
        suffix: canonical(&anchor.suffix),
        ..anchor.clone()
    }
}

/// Whether the anchor's text, prefix and suffix are at its offsets in `content`.
pub fn anchor_fits(content: &str, anchor: &Anchor) -> bool {
    anchored_span(content, anchor).is_some()
}

/// The byte range at the anchor's offsets, if its text is there, with its prefix
/// and suffix around it.
fn anchored_span(content: &str, anchor: &Anchor) -> Option<std::ops::Range<usize>> {
    let (start, end) = usv_range_to_bytes(content, anchor.start, anchor.end)?;
    let fits = !anchor.exact.is_empty()
        && content[start..end] == anchor.exact
        && content[..start].ends_with(&anchor.prefix)
        && content[end..].starts_with(&anchor.suffix);
    fits.then_some(start..end)
}

/// The byte range at the anchor's offsets, if the anchor can have been made on `content`:
/// its text is there with its context, and one that ended its block still does.
pub(crate) fn made_on(content: &str, anchor: &Anchor) -> Option<std::ops::Range<usize>> {
    let has_context = !anchor.prefix.is_empty() || !anchor.suffix.is_empty();
    anchored_span(content, anchor).filter(|at| {
        if has_context {
            keeps_block_edges(content, at, anchor)
        } else {
            !cuts_word(content, at)
        }
    })
}

/// Whether `at` begins its block if the anchor did, and ends it likewise.
///
/// The browser and [`crate::anchor::build_anchor`] don't agree on every block, such
/// as a footnote. So the end of a line, and the
/// start of one after its markers, count as edges too.
fn keeps_block_edges(content: &str, at: &std::ops::Range<usize>, anchor: &Anchor) -> bool {
    let line_before = content[..at.start].rsplit('\n').next().unwrap_or("");
    let line_after = content[at.end..].split('\n').next().unwrap_or("");
    // In `-5` or `#tag` there is no marker, but `>a` is a quote.
    let marked = line_before.is_empty() || line_before.ends_with([' ', '\t', '>']);
    let starts = !anchor.prefix.is_empty()
        || (marked && line_before.split_whitespace().all(is_block_marker));
    let ends = !anchor.suffix.is_empty() || line_after.trim().is_empty();
    if starts && ends {
        return true;
    }
    let start = content[..at.start].chars().count();
    let end = start + content[at.clone()].chars().count();
    let now = crate::anchor::build_anchor(content, &anchor.rev, start, end);
    (starts || now.prefix.trim().is_empty()) && (ends || now.suffix.trim().is_empty())
}

/// Whether `word` is what a block can start with before its text: the marker of a
/// quote, heading, list item, task, table cell or footnote.
fn is_block_marker(word: &str) -> bool {
    let number = word.strip_suffix(['.', ')']).unwrap_or("");
    matches!(word, "-" | "*" | "+" | "|" | "[" | "]" | "[x]" | "[X]")
        || word.chars().all(|c| c == '>')
        || (word.len() <= 6 && word.chars().all(|c| c == '#'))
        || (!number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
        || (word.starts_with("[^") && word.ends_with("]:"))
}

/// Whether `at` begins or ends within a word.
fn cuts_word(content: &str, at: &std::ops::Range<usize>) -> bool {
    cuts_word_before(content, at.start) || cuts_word_before(content, at.end)
}

fn cuts_word_before(content: &str, at: usize) -> bool {
    // `is_in_word` looks at two characters on each side.
    let mut near: Vec<char> = content[..at].chars().rev().take(2).collect();
    near.reverse();
    let middle = near.len();
    near.extend(content[at..].chars().take(2));
    is_in_word(&near, middle)
}

/// Whether position `at` of `text` is inside a word or number: between two word
/// characters, or next to a `.` or `,` that has a digit on both sides (Section 14.7).
fn is_in_word(text: &[char], at: usize) -> bool {
    let word = |i: usize| text.get(i).is_some_and(|&c| is_word_char(c));
    let digit = |i: usize| {
        text.get(i)
            .is_some_and(|&c| is_word_char(c) && c.is_numeric())
    };
    let point = |i: usize| digit(i - 1) && matches!(text[i], '.' | ',') && digit(i + 1);
    if at == 0 || at >= text.len() {
        return false;
    }
    (word(at - 1) && word(at)) || point(at) || (at > 1 && point(at - 1))
}

/// Whether `c` is a letter or digit of a script that has spaces between words. In
/// other scripts, any character can begin a word.
fn is_word_char(c: char) -> bool {
    let unspaced = matches!(c,
        '\u{0E00}'..='\u{109F}' // Thai, Lao, Tibetan, Myanmar
        | '\u{1100}'..='\u{11FF}' // Hangul Jamo
        | '\u{1780}'..='\u{17FF}' // Khmer
    );
    c.is_alphanumeric() && is_spaced(c) && !unspaced
}

/// Whether the anchor's prefix and suffix are around `at`, ignoring differences in
/// whitespace.
fn has_context_at(content: &str, at: &std::ops::Range<usize>, anchor: &Anchor) -> bool {
    let before = normalize_ws(&content[..at.start]);
    let after = normalize_ws(&content[at.end..]);
    before.ends_with(&normalize_ws(&anchor.prefix))
        && after.starts_with(&normalize_ws(&anchor.suffix))
}

/// The first two places where `text` occurs, ignoring differences in whitespace
/// unless it is nothing else. If a place has `text` as it is, that is the range:
/// `a ` in `a  b` has one of the two spaces.
pub(crate) fn matches_up_to_two(content: &str, text: &str) -> Vec<std::ops::Range<usize>> {
    if text.trim().is_empty() {
        return occurrences(content, text)
            .take(2)
            .map(|(at, _)| at..at + text.len())
            .collect();
    }
    let mut matches = ws_insensitive_matches(content, text, 2);
    for at in &mut matches {
        if let Some(from) = content[at.clone()].find(text) {
            *at = at.start + from..at.start + from + text.len();
        }
    }
    matches
}

/// The `(byte, USV)` offsets of each match of `anchor.exact`, if it isn't empty,
/// that has the anchor's prefix and suffix around it.
fn context_matches<'a>(
    content: &'a str,
    anchor: &'a Anchor,
) -> impl Iterator<Item = (usize, usize)> + 'a {
    let Anchor {
        exact,
        prefix,
        suffix,
        ..
    } = anchor;
    let before = (prefix.len(), prefix.chars().count());
    occurrences(content, format!("{prefix}{exact}{suffix}"))
        .filter(|_| !exact.is_empty())
        .map(move |(start, usv)| (start + before.0, usv + before.1))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every character of such a script can begin a word, so an old anchor
    /// without context doesn't cut one.
    #[test]
    fn an_anchor_without_context_can_be_inside_a_chinese_sentence() {
        let text = "成本是二十美元\n";
        let a = spot(text, "二十", 3, ("", ""));
        assert_eq!(
            locate_anchored_text(text, "", Some(text), &a),
            Ok(Some(9..15))
        );
        let text = "The costs.\n";
        let a = spot(text, "cost", 4, ("", ""));
        let found = locate_anchored_text(text, "", Some(text), &a);
        assert_eq!(found, Err(UnsureAnchor::Edited));
    }

    fn spot(rev_text: &str, exact: &str, start: usize, context: (&str, &str)) -> Anchor {
        assert!(rev_text.is_empty() || rev_text.contains(exact));
        make_anchor(
            "r",
            start,
            start + exact.chars().count(),
            exact,
            context.0,
            context.1,
        )
    }

    #[test]
    fn locating_uses_the_text_the_offsets_are_for() {
        let locate = |raw: &str, head: &str, a: &Anchor| {
            let text = crate::canon::canonicalize(raw);
            locate_anchored_text(&text, raw, Some(head), a).map(|at| at.map(|at| at.start))
        };
        let head = "é\nb\n\nSame.\n\nSame.\n";
        let crlf = head.replace('\n', "\r\n");
        // Offsets for the committed text (5, 12) and for the file (8, 17).
        for (start, found) in [(5, 6), (12, 13), (8, 6), (17, 13)] {
            let a = spot(head, "Same.", start, ("", ""));
            assert_eq!(locate(&crlf, head, &a), Ok(Some(found)), "{start}");
        }
        // For neither.
        let a = spot(head, "Same.", 0, ("", ""));
        assert_eq!(locate(&crlf, head, &a), Err(UnsureAnchor::Repeated));
        // For either, but not the same one.
        let head = "a\na\na\na\na\na\n\nS\n\nS\n".replace('S', "Same.");
        let crlf = head.replace('\n', "\r\n");
        let a = spot(&head, "Same.", 20, ("", ""));
        assert_eq!(locate(&crlf, &head, &a), Err(UnsureAnchor::Repeated));
        // Several lines selected in the file, and text that isn't committed.
        let a = spot("", "b\r\nc", 3, ("a\r\n", ""));
        assert_eq!(locate("a\r\nb\r\nc\r\n", "a\nb\nc\n", &a), Ok(Some(2)));
        let a = spot("", "new", 2, ("a ", " b"));
        assert_eq!(locate("a new b\n", "a b\n", &a), Ok(Some(2)));
    }

    #[test]
    fn locating_uncommitted_text_needs_more_than_its_offsets() {
        let locate = |text: &str, head: &str, a: &Anchor| {
            locate_anchored_text(text, text, Some(head), a).map(|at| at.map(|at| at.start))
        };
        // Made on "# T\n\nAnn: done\n\nBob: done\n", and then the lines were swapped.
        let ann = spot("", "done", 10, ("Ann: ", ""));
        let swapped = "# T\n\nBob: done\n\nAnn: done\n";
        assert_eq!(locate(swapped, "# T\n", &ann), Ok(Some(21)));
        let renamed = "# T\n\nBob: done\n";
        assert_eq!(locate(renamed, "# T\n", &ann), Err(UnsureAnchor::Edited));
        // Common words are fine if the context tells them apart.
        let the = spot("", "the", 11, ("See ", " new one."));
        let head = "Of the old, the best.\n";
        assert_eq!(
            locate(
                "# T\n\nx\n\nSee the new one. Of the old, the best.\n",
                head,
                &the
            ),
            Ok(Some(12))
        );
        // Made on a line that was then removed again.
        let head = "Alpha is done.\n\nBeta is open.\n";
        for start in [9, 40] {
            let gamma = spot("", "done", start, ("Gamma is ", "."));
            let found = locate(head, head, &gamma);
            assert_ne!(found, Ok(Some(9)), "{start}");
        }
        // One of several copies, some of which may be gone.
        let same = spot("", "Same.", 12, ("", ""));
        let text = "# T\n\nSame.\n\nSame.\n\nEnd.\n";
        assert_eq!(locate(text, "# T\n", &same), Err(UnsureAnchor::Repeated));
        let left = "# T\n\nSame.\n\nEnd.\n";
        assert_eq!(locate(left, "# T\n", &same), Err(UnsureAnchor::Edited));
    }

    #[test]
    fn locating_text_at_the_edge_of_its_block_needs_the_edge() {
        let locate = |raw: &str, head: &str, a: &Anchor| {
            let text = crate::canon::canonicalize(raw);
            locate_anchored_text(&text, raw, Some(head), a).map(|at| at.map(|at| at.start))
        };
        let edited = Err(UnsureAnchor::Edited);
        let ten = |start| spot("", "10", start, ("Cost: $", ""));
        // Uncommitted, and then changed, moved, or reverted.
        assert_eq!(
            locate("# T\n\nCost: $10\n", "# T\n", &ten(12)),
            Ok(Some(12))
        );
        assert_eq!(locate("# T\n\nCost: $100\n", "# T\n", &ten(12)), edited);
        assert_eq!(
            locate("# T\n\nx\n\nCost: $100\n", "# T\n", &ten(12)),
            edited
        );
        assert_eq!(locate("Cost: $100\n", "Cost: $100\n", &ten(7)), edited);
        // Committed, with offsets in a file with other line endings.
        let head = "# T\n\nCost: $10\n";
        assert_eq!(
            locate("# T\r\n\r\nCost: $10\r\n", head, &ten(14)),
            Ok(Some(12))
        );
        assert_eq!(locate("# T\r\n\r\nCost: $100\r\n", head, &ten(14)), edited);
        // A whole block.
        let fox = spot("", "Fox", 5, ("", ""));
        assert_eq!(locate("# T\n\nFox\n", "# T\n", &fox), Ok(Some(5)));
        assert_eq!(locate("# T\n\nFoxes ran.\n", "# T\n", &fox), edited);
        // It fits within a committed word, but wasn't made on that.
        let head = "# T\n\nCost: $100\n";
        assert_eq!(locate(&format!("{head}\nMore.\n"), head, &ten(12)), edited);
        let head = "# T\n\nFoxes ran.\n";
        assert_eq!(locate(&format!("{head}\nMore.\n"), head, &fox), edited);
        assert_eq!(locate(head, head, &fox), edited);
        assert_eq!(
            locate("-5\n", "-5\n", &spot("", "5", 1, ("", "\n"))),
            edited
        );
    }

    /// Offsets made on a file that has changed since fit neither text.
    #[test]
    fn locating_with_lost_offsets_needs_one_place_in_the_committed_text() {
        let locate = |text: &str, head: &str, a: &Anchor| {
            locate_anchored_text(text, text, Some(head), a).map(|at| at.map(|at| at.start))
        };
        // The second one, made on a file with CRLF line endings, and then deleted.
        let ten = spot("", "10", 25, ("Cost: $", ""));
        let two = "A\n\nCost: $10\n\nCost: $10\n";
        let repeated = Err(UnsureAnchor::Repeated);
        assert_eq!(locate("A\n\nCost: $10\n", two, &ten), repeated);
        // But not if they fit the file: it was made there, after the other was deleted.
        let ten_now = spot("", "10", 11, ("Cost: $", ""));
        let two_plans = "A\n\nCost: $10\n\nBe\n\nCost: $10\n";
        let left = "Be\n\nCost: $10\n";
        assert_eq!(locate(left, two_plans, &ten_now), Ok(Some(11)));
        // Or after its paragraph moved.
        let head = "Intro one.\n\nCost: $10\n\nTail two.\n";
        let moved = "Cost: $10\n\nIntro one.\n\nTail two.\n";
        let ten_first = spot("", "10", 7, ("Cost: $", ""));
        assert_eq!(locate(moved, head, &ten_first), Ok(Some(7)));
        // There was only one, which it may have been a copy of.
        let one = "A\n\nCost: $10\n";
        let edited = format!("New.\n\n{one}");
        assert_eq!(locate(&edited, one, &ten), Err(UnsureAnchor::Edited));
    }

    #[test]
    fn locating_accepts_the_edges_the_browser_sees() {
        // The browser ends a list item before a nested list, and knows footnotes.
        for (text, exact, context) in [
            ("- a\n- b item\n  - nested\n", "item", ("b ", "")),
            ("[^1]: Footnote text.\n", "Footnote", ("", " text.")),
            ("- [ ] Do it.\n", "Do", ("", " it.")),
            ("> 1. Do it.\n", "Do", ("", " it.")),
            ("## Do it.\n", "Do", ("", " it.")),
        ] {
            let start = text.find(exact).unwrap();
            let a = spot(text, exact, start, context);
            let edited = format!("{text}\nMore.\n");
            for now in [text, edited.as_str()] {
                let found = locate_anchored_text(now, now, Some(text), &a);
                assert_eq!(found, Ok(Some(start..start + exact.len())), "{now}");
            }
        }
    }

    #[test]
    fn locating_after_edits_counts_every_copy() {
        let locate = |text: &str, head: &str, a: &Anchor| {
            assert!(anchor_holds_exact(head, a));
            locate_anchored_text(text, text, Some(head), a)
        };
        let repeated = Err(UnsureAnchor::Repeated);
        // With other context, or differing in whitespace.
        let head = "A Same.\n\nB Same.\n";
        let a = spot(head, "Same.", 2, ("A ", ""));
        assert_eq!(locate("A Same.\n", head, &a), repeated);
        let head = "one two\n\nMid.\n\none\ntwo\n";
        let a = spot(head, "one two", 0, ("", ""));
        assert_eq!(locate("Mid.\n\none two\n", head, &a), repeated);
        // A copy was added.
        let head = "Same.\n\nB\n";
        let a = spot(head, "Same.", 0, ("", ""));
        assert_eq!(locate("Same.\n\nSame.\n\nB\n", head, &a), repeated);
        assert_eq!(locate("B\n", head, &a), Ok(None));
    }

    #[test]
    fn locating_follows_decomposed_text_to_its_canonical_form() {
        let head = "Un Caf\u{e9} noir.\n";
        let raw = "Un Cafe\u{301} noir.\n";
        let cafe = "Cafe\u{301}";
        let a = spot(raw, cafe, 3, ("Un ", " noir."));
        let locate = |raw: &str, a: &Anchor| {
            let text = crate::canon::canonicalize(raw);
            locate_anchored_text(&text, raw, Some(head), a)
                .map(|at| at.map(|at| text[at].to_string()))
        };
        let found = Ok(Some("Caf\u{e9}".to_string()));
        assert_eq!(locate(raw, &a), found);
        // Also with an uncommitted edit.
        assert_eq!(locate(&format!("{raw}\nMore.\n"), &a), found);
        // Half of the character isn't there any more.
        let a = spot(raw, "Cafe", 3, ("Un ", ""));
        assert_eq!(locate(raw, &a), Err(UnsureAnchor::Edited));
    }

    #[test]
    fn locating_whitespace_that_is_not_in_canonical_text_finds_nothing() {
        let a = spot("\t\n", "\t", 0, ("", ""));
        let found = locate_anchored_text("\n", "\t\n", Some("\n"), &a);
        assert_eq!(found, Err(UnsureAnchor::Edited));
    }

    #[test]
    fn locating_keeps_to_the_spaces_that_were_anchored() {
        let head = "a  b\n";
        for (exact, start, context) in [
            ("a ", 0, ("", " b")),
            (" b", 2, ("a ", "")),
            ("a  b", 0, ("", "")),
        ] {
            let a = spot(head, exact, start, context);
            let text = format!("New.\n\n{head}");
            let found = locate_anchored_text(&text, &text, Some(head), &a);
            let start = start + "New.\n\n".len();
            assert_eq!(found, Ok(Some(start..start + exact.len())), "{exact:?}");
        }
    }

    /// The browser makes anchors on the file, where offsets differ from those in the
    /// committed text even if nothing is uncommitted.
    #[test]
    fn locating_follows_offsets_in_the_file_past_an_edit_above() {
        let head = "One.\n\nTwo.\n\nThe cost is 10.\n";
        let crlf = head.replace('\n', "\r\n");
        for file in [
            head.to_string(),
            crlf.clone(),
            format!("\u{feff}{head}"),
            format!("\u{feff}{crlf}"),
        ] {
            for (exact, context) in [("10", ("The cost is ", ".")), ("The cost is 10.", ("", ""))] {
                let start = file[..file.find(exact).unwrap()].chars().count();
                let edited = file.replace("Two.", "Two more.");
                let text = crate::canon::canonicalize(&edited);
                let locate = |start| {
                    let a = spot(&file, exact, start, context);
                    locate_anchored_text(&text, &edited, Some(head), &a)
                };
                let at = text.find(exact).unwrap();
                let found = Ok(Some(at..at + exact.len()));
                assert_eq!(locate(start), found, "{file:?} {exact}");
                // On a copy further down that is gone.
                assert_eq!(locate(start + 19), Err(UnsureAnchor::Edited));
                // One pasted right above the original began where that was, so it has
                // the same anchor as the original, and is taken for it.
                let paragraph = file.find("The cost").unwrap();
                let (above, below) = file.split_at(paragraph);
                let copied = format!("{above}{below}{below}");
                let copy = spot(&copied, exact, start, context);
                let found_copy = locate_anchored_text(&text, &edited, Some(head), &copy);
                assert_eq!(found_copy, found);
            }
        }
    }

    /// A paragraph was copied, the copy anchored, and then removed again, all
    /// without a commit.
    #[test]
    fn locating_never_takes_the_original_for_a_copy_that_is_gone() {
        let head = "Intro.\n\nThe cost is 10.\n";
        let copied = format!("{head}\nThe cost is 10.\n");
        for (exact, context) in [("10", ("The cost is ", ".")), ("The cost is 10.", ("", ""))] {
            let start = copied.rfind(exact).unwrap();
            let a = spot(&copied, exact, start, context);
            let locate = |text: &str| {
                locate_anchored_text(text, text, Some(head), &a).map(|at| at.map(|at| at.start))
            };
            // Also with other uncommitted edits.
            let after = format!("{head}\nMore.\n");
            let before = format!("New.\n\n{head}");
            let beside = head.replace("Intro.", "Intro!");
            for text in [head, &after, &before, &beside] {
                assert_eq!(locate(text), Err(UnsureAnchor::Edited), "{exact} {text}");
            }
            // On the original.
            let start = head.find(exact).unwrap();
            let original = spot(head, exact, start, context);
            let found = locate_anchored_text(head, head, Some(head), &original);
            assert_eq!(found, Ok(Some(start..start + exact.len())), "{exact}");
        }
    }

    /// Canonicalization can remove what the context has, such as a space at the end of
    /// a line, so that only another copy of the text still has all of it.
    #[test]
    fn locating_never_takes_a_copy_that_has_lost_context() {
        let locate = |raw: &str, head: &str, a: &Anchor| {
            let text = crate::canon::canonicalize(raw);
            locate_anchored_text(&text, raw, Some(head), a)
        };
        let head = "Intro.\n\nTodo list for later.\n";
        let a = spot("", "Todo", 0, ("", " "));
        for raw in [
            format!("Todo \n\n{head}"),
            format!("Todo \r\n\r\n{}", head.replace('\n', "\r\n")),
        ] {
            assert_eq!(locate(&raw, head, &a), Ok(Some(0..4)), "{raw:?}");
        }
        // The copy is above, and text before it is canonicalized too.
        let raw = format!("Cafe\u{301}\n\n\n\n\n{head}\nTodo \n");
        let start = raw[..raw.rfind("Todo").unwrap()].chars().count();
        let a = spot("", "Todo", start, ("", " "));
        let at = crate::canon::canonicalize(&raw).rfind("Todo").unwrap();
        assert_eq!(locate(&raw, head, &a), Ok(Some(at..at + 4)));
        // The line before it is the same in canonical form.
        for (raw, prefix) in [
            ("Cafe\u{301} Todo  \nCaf\u{e9} Todo \n", "Caf\u{e9} "),
            ("\u{feff}Todo  \nTodo \n", ""),
            ("\u{feff}Todo\nTodo\n", ""),
        ] {
            let start = raw[..raw.rfind("Todo").unwrap()].chars().count();
            let suffix = if raw.ends_with(" \n") { " " } else { "" };
            let a = spot("", "Todo", start, (prefix, suffix));
            let text = crate::canon::canonicalize(raw);
            let at = text.rfind("Todo").unwrap();
            let found = Ok(Some(at..at + 4));
            assert_eq!(locate(raw, &text, &a), found, "{raw:?}");
            // Without context, copies in an edited file aren't told apart.
            let has_context = !prefix.is_empty() || !suffix.is_empty();
            let or_repeated = if has_context {
                found
            } else {
                Err(UnsureAnchor::Repeated)
            };
            assert_eq!(locate(raw, "Intro.\n", &a), or_repeated, "{raw:?}");
        }
        // The space was anchored too, and isn't there any more.
        let a = spot("", "Todo ", 2, ("- ", ""));
        let raw = "- Todo \n\nIntro.\n\n- Todo list\n";
        let found = locate(raw, "Intro.\n", &a);
        assert_eq!(found, Err(UnsureAnchor::Edited));
    }

    /// Selections that begin or end in whitespace that canonicalization removes.
    #[test]
    fn locating_a_selection_with_removed_whitespace_at_its_edge() {
        for (raw, exact, start, found) in [
            // Everything in a file with blank lines at its end.
            (" T\n\n", " T\n\n", 0, 0..3),
            // A hard line break keeps two of its spaces.
            ("x   \n\n\n\nTT", "x   ", 0, 0..3),
            ("   \nT", "\nT", 3, 2..4),
            ("Todo \nx\n", "Todo ", 0, 0..4),
            // The next line's indentation isn't the space of the blank line.
            ("a\n \n  foo\n", "a\n ", 0, 0..2),
            // Part of a hard line break.
            ("x  \ny\n", "x ", 0, 0..2),
            // Its last two spaces are kept, not what is before them.
            ("a\t  \nb\n", "a\t", 0, 0..1),
            ("a\n\n\n\nb\t  \nc\n", "b\t ", 5, 4..6),
        ] {
            let text = crate::canon::canonicalize(raw);
            let a = spot(raw, exact, start, ("", ""));
            let at = locate_anchored_text(&text, raw, Some(&text), &a);
            assert_eq!(at, Ok(Some(found)), "{raw:?}");
        }
        // The space before the selection isn't in it.
        let raw = "a   \nb\n";
        let text = crate::canon::canonicalize(raw);
        let at = canonical_span(raw, &text, &canonical_starts(raw), 2..6);
        assert_eq!(at, Some(2..5));
        // Of three spaces, the first is removed. Without context, the offsets fit the
        // committed text too, where the space is a kept one.
        let raw = "x   \ny\n";
        let text = crate::canon::canonicalize(raw);
        let locate = |suffix| {
            let a = spot(raw, "x ", 0, ("", suffix));
            locate_anchored_text(&text, raw, Some(&text), &a)
        };
        assert_eq!(locate("  "), Ok(Some(0..1)));
        assert_eq!(locate(""), Err(UnsureAnchor::Repeated));
        // Nothing is left of a tab before the kept spaces.
        for (raw, start) in [("a\t  \nb\n", 1), ("a\n\n\n\n\n\t  \nb\n", 6)] {
            let text = crate::canon::canonicalize(raw);
            let a = spot(raw, "\t", start, ("", ""));
            let at = locate_anchored_text(&text, raw, Some(&text), &a);
            assert_eq!(at, Err(UnsureAnchor::Edited), "{raw:?}");
        }
        // As above, but the offsets also fit the committed text, with that indentation.
        let raw = "a\n\n\n \n  foo\n";
        let text = crate::canon::canonicalize(raw);
        let at = canonical_span(raw, &text, &canonical_starts(raw), 0..5);
        assert_eq!(at, Some(0..4));
        let a = spot(raw, "a\n\n\n ", 0, ("", ""));
        let found = locate_anchored_text(&text, raw, Some(&text), &a);
        assert_eq!(found, Err(UnsureAnchor::Repeated));
    }

    /// So that finding a position never canonicalizes most of the file.
    #[test]
    fn canonical_starts_are_after_every_kind_of_line_ending() {
        let starts = canonical_starts("a\rb\r\nc\n\r\rd\re");
        assert_eq!(starts, [(0, 0), (2, 2), (5, 4), (7, 6), (11, 10)]);
    }

    /// Each part of a file is where canonicalizing all that is before it says.
    #[test]
    fn canonical_starts_are_where_the_whole_text_has_them() {
        let parts = [
            "\u{feff}", "a", "e\u{301}", " ", "\t", "\n", "\r\n", "\r", "\u{301}", "\u{a0}",
        ];
        let count = parts.len();
        for n in 0..count.pow(5) {
            let raw: String = (0..5).map(|i| parts[n / count.pow(i) % count]).collect();
            let raw = format!("{raw}\nb\n");
            for (from, canonical_from) in canonical_starts(&raw) {
                let whole = canonicalize(&format!("{}x", &raw[..from]));
                assert_eq!(canonical_from, whole.len() - "x\n".len(), "{raw:?} {from}");
            }
        }
    }

    /// Whether `check` succeeds, and in less than a minute. If the work is linear it takes
    /// about a second, and otherwise much longer than a minute.
    fn succeeds_fast(check: impl FnOnce() -> bool + Send + 'static) -> bool {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(check()));
        let result = receive.recv_timeout(std::time::Duration::from_secs(60));
        result == Ok(true)
    }

    /// Comparing the text at each of the 500,000 positions would take minutes.
    #[test]
    fn finding_every_match_of_repetitive_text_is_fast() {
        assert!(succeeds_fast(|| {
            let content = "-".repeat(1_000_000);
            let half = &content[..500_000];
            let last = 500_000;
            assert_eq!(find_all_exact(&content, half).len(), last + 1);
            assert_eq!(find_ws_insensitive_matches(&content, half).len(), last + 1);
            let a = spot(&content, half, 2_000_000, ("-", ""));
            find_anchor_in_content(&content, &a) == Some((last, 2 * last))
        }));
    }

    /// Reading the rest of the line after each of its markers would take minutes.
    #[test]
    fn a_long_line_of_markers_is_read_once() {
        let n = 500_000;
        for (markers, rest) in [
            ("- ".repeat(n), "x".to_string()),
            ("- ".repeat(n), format!("x{}", " -".repeat(n))),
            ("- * ".repeat(n / 2), format!("x{}", " ".repeat(n))),
            ("> - [ ] ".repeat(n), format!("x{}", " -".repeat(n))),
            ("[^1]: * ".repeat(n), format!("x{}", " *".repeat(n))),
        ] {
            assert!(succeeds_fast(move || {
                let line: Vec<char> = markers.chars().chain(rest.chars()).collect();
                assert!(!is_closed(&line));
                assert_eq!(block_start(&line), Some(markers.len()));
                // The line above decides where the block of the text begins.
                let text = format!("{markers}{rest}\nSome text.\n");
                let start = markers.len() + rest.len() + 1;
                let a = spot(&text, "Some", start, ("", " text."));
                let result = reanchor(&a, &format!("New.\n\n{text}"), "s");
                result.state == AnchorState::Attached && result.anchor.start == start + 6
            }));
        }
    }

    /// Reading all of the whitespace, or all lines above, at each match would take minutes.
    #[test]
    fn re_anchoring_whitespace_in_a_lot_of_it_is_fast() {
        let n = 400_000;
        let spaces = " ".repeat(n);
        let padded = ("c    ", "    c");
        for (text, context) in [
            (format!("a{spaces}b"), padded),
            (format!("a{}b", "         \n".repeat(n / 10)), padded),
            (format!("a{spaces}b"), ("", "")),
            (format!("a{spaces}\nb"), ("", "")),
            // These lines aren't code, as they continue a paragraph.
            (format!("a\n{}", "    b\n".repeat(n / 4)), ("", "")),
        ] {
            assert!(succeeds_fast(move || {
                let at = text.len();
                let a = make_anchor("r", at, at + 1, " ", context.0, context.1);
                // The closest match doesn't fit, so all others that score enough were tried.
                reanchor(&a, &text, "s").state == AnchorState::Stale
            }));
        }
    }

    /// Reading all of the new whitespace for each comment would take minutes. Its stored
    /// context has none there, so one character of it is enough.
    #[test]
    fn comments_next_to_a_lot_of_new_whitespace_are_fast() {
        let n = 1_000_000;
        for (text, start, exact, context) in [
            // The prefix still fits.
            (format!("aX{}y", " ".repeat(n)), 1, "X", ("a", "y")),
            // It still ends its block.
            ("\n".repeat(n), 1, "\n", ("a", "")),
        ] {
            assert!(succeeds_fast(move || {
                let anchor = make_anchor("r", start, start + 1, exact, context.0, context.1);
                let comment = serde_json::json!({
                    "id": "c", "type": "comment", "status": "active", "anchor": anchor,
                });
                // They stay where they are, but the text after them has changed.
                let updates = reanchor_all_comments(&vec![comment; 50_000], &text, "s");
                let is_kept = |(record, state): &(serde_json::Value, AnchorState)| {
                    *state == AnchorState::Attached && record["anchor"]["start"] == start
                };
                updates.len() == 50_000 && updates.iter().all(is_kept)
            }));
        }
    }

    /// Compares all lines of up to 6 of these characters with reading the rest of the line
    /// after each marker.
    #[test]
    fn looking_up_where_a_rule_can_begin_changes_nothing() {
        let mut lines = vec![String::new()];
        for _ in 0..6 {
            let longer = lines
                .iter()
                .flat_map(|l| "-* >x".chars().map(move |c| format!("{l}{c}")));
            lines = longer.chain([String::new()]).collect();
        }
        for line in lines {
            let chars: Vec<char> = line.chars().collect();
            let mut at = quote_markers(&chars);
            let mut starts = false;
            let expected = loop {
                let rest = &chars[at..];
                let is_rule = matches!(rest.first(), Some('-' | '*'))
                    && rest.iter().all(|&c| c == rest[0] || c.is_whitespace());
                if is_rule {
                    break (true, Some(at));
                }
                let Some(len) = list_marker(rest) else {
                    break (rest.is_empty(), starts.then_some(at));
                };
                starts = true;
                at += len;
                at += quote_markers(&chars[at..]);
            };
            let got = (is_closed(&chars), block_start(&chars));
            assert_eq!(got, expected, "{line:?}");
        }
    }

    /// Compares all texts of up to 5 of these lines with the definition in Section 14.7.
    #[test]
    fn code_lines_are_found_as_defined() {
        fn is_code(lines: &[Vec<char>], is_whole: bool) -> bool {
            let (line, above) = lines.split_last().unwrap();
            let Some(previous) = above.last() else {
                return is_whole && is_indented(line);
            };
            // The first line of a stored text may have had more quote markers.
            let is_known = is_whole || above.len() > 1;
            is_indented(line)
                && (is_closed(previous)
                    || (is_known && quote_depth(line) > quote_depth(previous))
                    || is_code(above, is_whole))
        }
        let mut texts: Vec<Vec<&str>> = vec![vec![]];
        for _ in 0..5 {
            let longer = texts.iter().flat_map(|text| {
                ["a", "    a", "", "> a", ">     a", "---"]
                    .map(|line| [&text[..], &[line]].concat())
            });
            texts = longer.chain([vec![]]).collect();
        }
        for text in texts.iter().filter(|text| !text.is_empty()) {
            let lines: Vec<Vec<char>> = text.iter().map(|line| line.chars().collect()).collect();
            let chars: Vec<char> = text.join("\n").chars().collect();
            for is_whole in [true, false] {
                let code = CodeLines::new(is_whole);
                let mut begin = 0;
                for (i, line) in lines.iter().enumerate() {
                    let expected = is_code(&lines[..=i], is_whole);
                    let got = code.contains(&chars, begin);
                    assert_eq!(got, expected, "line {i} of {text:?}, whole: {is_whole}");
                    begin += line.len() + 1;
                }
            }
        }
    }

    /// What is remembered from one match to the next doesn't change the result.
    #[test]
    fn the_context_fits_the_same_after_other_matches() {
        let mut texts = vec![String::new()];
        for _ in 0..7 {
            let longer = |t: &String| [' ', '\n', 'x', '>'].map(|c| format!("{t}{c}"));
            texts = texts.iter().flat_map(longer).collect();
        }
        let contexts = [
            ("", ""),
            ("x", "x"),
            ("x ", " x"),
            ("x\n", "\nx"),
            (" x ", "  x"),
        ];
        for text in texts {
            let new = NewText::new(&text);
            for (exact, (prefix, suffix)) in [" ", "\n", "x"]
                .into_iter()
                .flat_map(|exact| contexts.map(|context| (exact, context)))
            {
                let a = make_anchor("r", 0, 1, exact, prefix, suffix);
                let context = StoredContext::new(&a);
                for start in find_all_exact(&text, exact) {
                    let got = context.fits_in_block(&new, start, start + 1);
                    let fresh = StoredContext::new(&a);
                    let want = fresh.fits_in_block(&new, start, start + 1);
                    assert_eq!(got, want, "{a:?} at {start} in {text:?}");
                }
            }
        }
    }

    #[test]
    fn finding_text_at_its_position_needs_no_search() {
        // Every one of 500,000 positions matches, at 500,000 characters each.
        let content = "-".repeat(1_000_000);
        let a = spot(&content, &content[..500_000], 400_000, ("", ""));
        let found = Some((400_000, 900_000));
        assert_eq!(find_anchor_in_content(&content, &a), found);
        let located = locate_anchored_text(&content, &content, Some(&content), &a);
        assert_eq!(located, Ok(Some(400_000..900_000)));
    }

    thread_local! {
        // Counts calls to `markdown_plaintext_ws_map`, so tests can assert
        // the step-2c render is shared across a batch rather than redone
        // per anchor. A thread-local (reset at the start of each test) is
        // enough isolation here: libtest may reuse worker threads across
        // tests, but each test body runs to completion on its thread before
        // that thread picks up another test, so no two tests' counts can
        // interleave on the same thread.
        pub(super) static MARKDOWN_PLAINTEXT_RENDER_COUNT: std::cell::Cell<usize> =
            const { std::cell::Cell::new(0) };

        // How often a new text was decoded, counted for the same reason.
        pub(super) static NEW_TEXT_COUNT: std::cell::Cell<usize> =
            const { std::cell::Cell::new(0) };

        // The scan the last step 4 search on this thread ran, so tests can
        // assert it without timing the search. Isolated as above.
        pub(super) static LAST_STEP4_SCAN: std::cell::Cell<Option<Step4Scan>> =
            const { std::cell::Cell::new(None) };

        // The cells `bounded_levenshtein` has filled on this thread, so tests
        // can bound its work without timing it. Isolated as above.
        pub(super) static LEVENSHTEIN_CELLS: std::cell::Cell<u64> =
            const { std::cell::Cell::new(0) };
    }

    fn make_anchor(
        rev: &str,
        start: usize,
        end: usize,
        exact: &str,
        prefix: &str,
        suffix: &str,
    ) -> Anchor {
        Anchor {
            rev: rev.to_string(),
            start,
            end,
            exact: exact.to_string(),
            prefix: prefix.to_string(),
            suffix: suffix.to_string(),
        }
    }

    #[test]
    fn test_reanchor_huge_start_does_not_panic() {
        // Anchors arrive from untrusted clients; offsets near usize::MAX must
        // not overflow in the position checks or tie-break distances.
        let content = "# Doc\n\nHello world\n\nab ab\n";
        for start in [usize::MAX, usize::MAX - 1, 1usize << 63, (1usize << 63) + 7] {
            let run = |exact: &str| {
                reanchor(
                    &make_anchor("old", start, start, exact, "", ""),
                    content,
                    "new",
                )
            };
            // Step 2: unique exact match.
            assert_eq!(run("Hello world").state, AnchorState::Attached);
            // Step 3: two occurrences, resolved by distance to `start`.
            assert_eq!(run("ab").state, AnchorState::Attached);
            // Step 4: fuzzy window lies past the end of the document.
            assert_eq!(run("Hello wrld").state, AnchorState::Orphaned);
            assert_eq!(run("x").state, AnchorState::Orphaned);
        }
    }

    // -- Similarity tests --

    #[test]
    fn test_similarity_identical() {
        assert!((similarity("hello", "hello") - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_similarity_empty_both() {
        assert!((similarity("", "") - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_similarity_one_empty() {
        assert!((similarity("hello", "") - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_similarity_one_char_diff() {
        // "hello" vs "hallo" = 1 edit, max len 5 → 1 - 1/5 = 0.8
        let sim = similarity("hello", "hallo");
        assert!((sim - 0.8).abs() < f64::EPSILON);
    }

    #[test]
    fn test_similarity_unicode() {
        // Test with multi-byte unicode
        let sim = similarity("héllo", "héllo");
        assert!((sim - 1.0).abs() < f64::EPSILON);
    }

    // -- Step 1: Exact Position Match --

    #[test]
    fn test_step1_exact_position() {
        let content = "Hello, world!\n";
        let anchor = make_anchor("rev1", 7, 12, "world", "Hello, ", "!\n");
        let result = reanchor(&anchor, content, "rev2");
        assert_eq!(result.state, AnchorState::Attached);
        assert_eq!(result.anchor.start, 7);
        assert_eq!(result.anchor.end, 12);
        assert_eq!(result.anchor.rev, "rev2");
    }

    // -- Step 2: Exact Text Search (single match) --

    #[test]
    fn test_step2_single_exact_match() {
        // Text moved from position 7 to position 14
        let anchor = make_anchor("rev1", 7, 12, "world", "Hello, ", "!\n");
        let new_content = "Some new text, world!\n";
        let result = reanchor(&anchor, new_content, "rev2");
        assert_eq!(result.state, AnchorState::Attached);
        assert_eq!(result.anchor.exact, "world");
        // Verify it found the correct position
        let chars: Vec<char> = new_content.chars().collect();
        let found: String = chars[result.anchor.start..result.anchor.end]
            .iter()
            .collect();
        assert_eq!(found, "world");
    }

    // -- Step 3: Context-Scored Multiple Matches --

    #[test]
    fn test_step3_multiple_matches_context_scores() {
        // "world" appears twice, context should disambiguate
        let anchor = make_anchor("rev1", 7, 12, "world", "Hello, ", "!\n");
        let new_content = "Goodbye world! Hello, world!\n";
        let result = reanchor(&anchor, new_content, "rev2");
        assert_eq!(result.state, AnchorState::Attached);
        // Should pick the one with matching context "Hello, " prefix
        assert_eq!(result.anchor.exact, "world");
        let chars: Vec<char> = new_content.chars().collect();
        let found: String = chars[result.anchor.start..result.anchor.end]
            .iter()
            .collect();
        assert_eq!(found, "world");
        // The second occurrence has "Hello, " prefix
        assert_eq!(result.anchor.start, 22);
    }

    #[test]
    fn test_step3_orphaned_low_context_score() {
        // "world" appears twice but neither has matching context → ORPHANED
        let anchor = make_anchor("rev1", 7, 12, "world", "Hello, ", "!\n");
        let new_content = "zzz world zzz aaa world bbb\n";
        let result = reanchor(&anchor, new_content, "rev2");
        assert_eq!(result.state, AnchorState::Orphaned);
        // ORPHANED should preserve original anchor
        assert_eq!(result.anchor.rev, "rev1");
        assert_eq!(result.anchor.start, 7);
    }

    #[test]
    fn test_step3_shrunken_document_stays_attached() {
        // Far more text was deleted than remains, so the distance exceeds
        // 1.5 × document_length. Proximity bottoms out at 0 instead of going
        // negative, and matching context alone (0.8) keeps the anchor ATTACHED.
        let anchor = make_anchor("rev1", 1000, 1005, "world", "Hello, ", "!\n");
        let new_content = "Hello, world!\n\nGoodbye world.\n";
        let result = reanchor(&anchor, new_content, "rev2");
        let distance = anchor.start - 7;
        assert!(2 * distance > 3 * new_content.chars().count());
        assert_eq!(result.state, AnchorState::Attached);
        // The matching context wins, though the other occurrence is closer.
        assert_eq!(result.anchor.start, 7);
    }

    // Score of the match at `start` for a 1-USV `exact`, to pin the arithmetic.
    // Outcomes are covered by spec/fixtures/reanchor.json.
    fn score(prefix: &str, suffix: &str, anchor_start: usize, doc: &str, start: usize) -> f64 {
        let chars = |s: &str| s.chars().collect::<Vec<char>>();
        step3_score(
            &chars(prefix),
            &chars(suffix),
            anchor_start,
            &chars(doc),
            start,
            start + 1,
        )
    }

    #[test]
    fn test_step3_score_empty_side_gives_its_weight_to_the_other() {
        // Suffix similarity 0.5, proximity 1.0. An empty prefix used to add a
        // constant 0.4, for 0.8.
        let s = score("", "abcd", 2, "zzXabyyzz", 2);
        assert!((s - (0.5 * 0.8 + 0.2)).abs() < 1e-12, "{s}");
        let s = score("abcd", "", 4, "yycdXzz", 4);
        assert!((s - (0.5 * 0.8 + 0.2)).abs() < 1e-12, "{s}");
    }

    #[test]
    fn test_step3_score_truncated_window_is_not_penalized_for_length() {
        // 15 USVs before the match, all matching the end of a 64-USV prefix.
        // Comparing against all 64 capped the score at 0.694.
        let near = "fifteen chars: ";
        let prefix = format!("{}{near}", "p".repeat(49));
        assert_eq!((near.len(), prefix.len()), (15, 64));
        let s = score(&prefix, "abc", 15, &format!("{near}Xabc"), 15);
        assert!((s - 1.0).abs() < 1e-12, "{s}");
        // Same at the document end.
        let suffix = format!(" fifteen chars:{}", "s".repeat(49));
        let s = score("abc", &suffix, 3, "abcX fifteen chars:", 3);
        assert!((s - 1.0).abs() < 1e-12, "{s}");
    }

    #[test]
    fn test_step3_score_window_below_minimum_overlap() {
        // 7 matching USVs of a 64-USV context score 7/64; 8 score 1.0.
        let near = "abcdefgh";
        let prefix = format!("{}{near}", "p".repeat(56));
        let s = score(&prefix, "xyz", 7, "bcdefghXxyz", 7);
        assert!((s - (7.0 / 64.0 * 0.4 + 0.4 + 0.2)).abs() < 1e-12, "{s}");
        let s = score(&prefix, "xyz", 8, "abcdefghXxyz", 8);
        assert!((s - 1.0).abs() < 1e-12, "{s}");
        // Same at the document end.
        let suffix = format!("{near}{}", "s".repeat(56));
        let s = score("xyz", &suffix, 3, "xyzXabcdefg", 3);
        assert!((s - (0.4 + 7.0 / 64.0 * 0.4 + 0.2)).abs() < 1e-12, "{s}");
        let s = score("xyz", &suffix, 3, "xyzXabcdefgh", 3);
        assert!((s - 1.0).abs() < 1e-12, "{s}");
    }

    #[test]
    fn test_step3_score_no_room_for_a_side() {
        // A stored side with no window scores 0 and keeps its weight.
        let s = score("before", "abc", 0, "Xabc", 0);
        assert!((s - (0.4 + 0.2)).abs() < 1e-12, "{s}");
        let s = score("before", "", 0, "Xabc", 0);
        assert!((s - 0.2).abs() < 1e-12, "{s}");
    }

    // -- Step 4: Fuzzy Search --

    #[test]
    fn test_step4_fuzzy_match_stale() {
        // "world" changed to "worxd" (1 edit, sim = 1-1/5 = 0.8)
        // 0.80 <= 0.8 < 0.92 → STALE
        let anchor = make_anchor("rev1", 7, 12, "world", "Hello, ", "!\n");
        let new_content = "Hello, worxd!\n";
        let result = reanchor(&anchor, new_content, "rev2");
        assert_eq!(result.state, AnchorState::Stale);
        assert_eq!(result.anchor.exact, "worxd");
    }

    #[test]
    fn test_step4_fuzzy_match_high_similarity() {
        // Long text with small change → high similarity → ATTACHED
        let anchor = make_anchor("rev1", 0, 20, "This is a long text.", "", " More.");
        let new_content = "This is a long textt. More.\n";
        let result = reanchor(&anchor, new_content, "rev2");
        // sim("This is a long text.", "This is a long textt") = 1 - 1/20 = 0.95 → ATTACHED
        assert_eq!(result.state, AnchorState::Attached);
    }

    #[test]
    fn test_step4_orphaned() {
        // Completely different text → ORPHANED
        let anchor = make_anchor("rev1", 0, 5, "hello", "", "");
        let new_content = "zzzzzzzzzzz\n";
        let result = reanchor(&anchor, new_content, "rev2");
        assert_eq!(result.state, AnchorState::Orphaned);
    }

    // -- Precondition: empty document --

    #[test]
    fn test_precondition_empty_document() {
        let anchor = make_anchor("rev1", 0, 5, "hello", "", "");
        let result = reanchor(&anchor, "", "rev2");
        assert_eq!(result.state, AnchorState::Orphaned);
    }

    // -- find_all_exact --

    #[test]
    fn test_find_all_exact_basic() {
        let results = find_all_exact("hello world hello", "hello");
        assert_eq!(results, vec![0, 12]);
    }

    #[test]
    fn test_find_all_exact_none() {
        let results = find_all_exact("hello world", "xyz");
        let empty: Vec<usize> = vec![];
        assert_eq!(results, empty);
    }

    #[test]
    fn test_find_all_exact_empty_needle() {
        let results = find_all_exact("hello", "");
        let empty: Vec<usize> = vec![];
        assert_eq!(results, empty);
    }

    // -- No-op when already on same revision --

    #[test]
    fn test_skip_same_revision() {
        let comments = vec![serde_json::json!({
            "id": "c1",
            "type": "comment",
            "status": "active",
            "anchor": {
                "rev": "rev1",
                "start": 0,
                "end": 5,
                "exact": "hello",
                "prefix": "",
                "suffix": " world"
            },
            "thread_id": "c1",
            "parent_comment_id": null,
            "contributor": "c7a3f9b2e1d04f6a",
            "body": "test",
            "created_at": "2026-01-01T00:00:00Z",
            "last_modified": "2026-01-01T00:00:00Z",
            "resolved_at": null,
            "resolved_by": null,
            "deleted_at": null
        })];

        let updates = reanchor_all_comments(&comments, "hello world\n", "rev1");
        assert_eq!(updates.len(), 0);
    }

    // -- reanchor_all_comments integration --

    #[test]
    fn test_reanchor_all_comments_basic() {
        let comments = vec![serde_json::json!({
            "id": "c1",
            "type": "comment",
            "status": "active",
            "anchor": {
                "rev": "old_rev",
                "start": 0,
                "end": 5,
                "exact": "hello",
                "prefix": "",
                "suffix": " world"
            },
            "thread_id": "c1",
            "parent_comment_id": null,
            "contributor": "c7a3f9b2e1d04f6a",
            "body": "test comment",
            "created_at": "2026-01-01T00:00:00Z",
            "last_modified": "2026-01-01T00:00:00Z",
            "resolved_at": null,
            "resolved_by": null,
            "deleted_at": null
        })];

        // Text moved to a different position → update should be written
        let updates = reanchor_all_comments(&comments, "prefix hello world\n", "new_rev");
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].1, AnchorState::Attached);
        assert_eq!(updates[0].0["anchor"]["rev"], "new_rev");
        // Position should have shifted
        assert_eq!(updates[0].0["anchor"]["start"], 7);
    }

    fn pending_suggestion(exact: &str, start: usize) -> serde_json::Value {
        serde_json::json!({
            "id": "s1",
            "type": "suggestion",
            "status": "pending",
            "anchor": {
                "rev": "old_rev",
                "start": start,
                "end": start + exact.chars().count(),
                "exact": exact,
                "prefix": "",
                "suffix": ""
            },
            "contributor": "c7a3f9b2e1d04f6a",
            "replacement": "try leaving a short comment of your own.",
            "created_at": "2026-01-01T00:00:00Z",
            "last_modified": "2026-01-01T00:00:00Z",
            "applied_at": null,
            "applied_in_rev": null
        })
    }

    fn active_comment(exact: &str, start: usize) -> serde_json::Value {
        serde_json::json!({
            "id": "c1",
            "type": "comment",
            "status": "active",
            "anchor": {
                "rev": "old_rev",
                "start": start,
                "end": start + exact.chars().count(),
                "exact": exact,
                "prefix": "",
                "suffix": ""
            },
            "thread_id": "c1",
            "parent_comment_id": null,
            "contributor": "c7a3f9b2e1d04f6a",
            "body": "note",
            "created_at": "2026-01-01T00:00:00Z",
            "last_modified": "2026-01-01T00:00:00Z",
            "resolved_at": null,
            "resolved_by": null,
            "deleted_at": null
        })
    }

    /// Once the text a pending suggestion replaces has been edited,
    /// fuzzy re-anchoring used to retarget the suggestion onto an approximate
    /// window of the new text (here, the sentence minus its new trailing `!`)
    /// and rewrite `exact` to match, so accepting it spliced the stale
    /// replacement over that window and left the rest of the edited text behind
    /// ("…of your own.!"). The suggestion's replacement only makes sense against
    /// the text it was written for, so it must keep its original anchor and be
    /// flagged STALE instead.
    #[test]
    fn test_reanchor_suggestion_whose_text_changed_is_stale_not_retargeted() {
        let exact = "try leaving a comment or a suggestion of your own.";
        let old = format!("Open this document, and\n{exact}\n");
        let start = old.find(exact).unwrap();
        let sug = pending_suggestion(exact, start);
        let new_content = old.replace("of your own.", "of your own!");

        let updates = reanchor_all_comments(std::slice::from_ref(&sug), &new_content, "new_rev");
        assert_eq!(updates.len(), 1);
        let (obj, state) = &updates[0];
        assert_eq!(*state, AnchorState::Stale);
        assert_eq!(obj["anchor_state"], "stale");
        assert_eq!(
            obj["anchor"], sug["anchor"],
            "a suggestion's anchor must keep the text its replacement was written for"
        );

        // Idempotent: re-processing the flagged record writes nothing new.
        let again = reanchor_all_comments(std::slice::from_ref(obj), &new_content, "new_rev");
        assert!(again.is_empty());
    }

    /// Markup added inside the span (found via step 2c) is a text change too.
    #[test]
    fn test_reanchor_suggestion_with_markup_added_is_stale() {
        let exact = "try leaving a comment or a suggestion of your own.";
        let old = format!("Intro.\n\n{exact}\n");
        let sug = pending_suggestion(exact, old.find(exact).unwrap());
        let new_content = old.replace("a comment", "a `comment`");

        let updates = reanchor_all_comments(std::slice::from_ref(&sug), &new_content, "new_rev");
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].1, AnchorState::Stale);
        assert_eq!(updates[0].0["anchor"], sug["anchor"]);
    }

    /// A bigger rewrite lands in the 0.80–0.92 fuzzy band, which is STALE for a
    /// comment too. Both keep their original anchor.
    #[test]
    fn test_reanchor_in_stale_band_keeps_original_anchor() {
        let exact = "try leaving a comment or a suggestion of your own.";
        let old = format!("Intro.\n\n{exact}\n");
        let start = old.find(exact).unwrap();
        let new_content = old.replace("a comment or a", "one note or a");

        for record in [
            pending_suggestion(exact, start),
            active_comment(exact, start),
        ] {
            let updates =
                reanchor_all_comments(std::slice::from_ref(&record), &new_content, "new_rev");
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].1, AnchorState::Stale);
            assert_eq!(updates[0].0["anchor"], record["anchor"]);
        }
    }

    /// Restoring the edited text re-attaches a STALE suggestion.
    #[test]
    fn test_reanchor_stale_suggestion_reattaches_when_text_restored() {
        let exact = "try leaving a comment or a suggestion of your own.";
        let old = format!("Intro.\n\n{exact}\n");
        let sug = pending_suggestion(exact, old.find(exact).unwrap());
        let edited = old.replace("of your own.", "of your own!");
        let (stale, _) = reanchor_all_comments(std::slice::from_ref(&sug), &edited, "rev2")
            .pop()
            .unwrap();

        let updates = reanchor_all_comments(&[stale], &format!("# H\n\n{old}"), "rev3");
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].1, AnchorState::Attached);
        assert_eq!(updates[0].0["anchor_state"], "attached");
        assert_eq!(updates[0].0["anchor"]["rev"], "rev3");
        assert_eq!(updates[0].0["anchor"]["exact"], exact);
    }

    /// The span check counts USVs, not bytes: multibyte text before and
    /// inside the span must not shift it.
    #[test]
    fn test_reanchor_suggestion_after_multibyte_text() {
        let exact = "naïve café 🎉 text";
        let old = format!("Ünïcödé 🎉 intro.\n\n{exact}\n");
        let start = old[..old.find(exact).unwrap()].chars().count();
        let sug = pending_suggestion(exact, start);

        // Re-wrapped (step 2b) after more multibyte text was added ahead of it.
        let new_content = format!("前置き 🎉🎉\n\n{}", old.replace("café 🎉", "café\n🎉"));
        let updates = reanchor_all_comments(std::slice::from_ref(&sug), &new_content, "new_rev");
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].1, AnchorState::Attached);
        assert_eq!(updates[0].0["anchor"]["rev"], "new_rev");
    }

    #[test]
    fn test_span_matches_ignoring_ws_bounds() {
        let a = |start, end| Anchor {
            rev: String::new(),
            start,
            end,
            exact: String::new(),
            prefix: String::new(),
            suffix: String::new(),
        };
        let content = "é b\nc";
        assert!(span_matches_ignoring_ws(content, &a(0, 3), "é b"));
        assert!(span_matches_ignoring_ws(content, &a(2, 5), "b c"));
        assert!(!span_matches_ignoring_ws(content, &a(2, 5), "b"));
        // Zero-length span at the end of the content matches empty text.
        assert!(span_matches_ignoring_ws(content, &a(5, 5), ""));
        // Out of range or inverted spans never match.
        assert!(!span_matches_ignoring_ws(content, &a(3, 6), "\nc"));
        assert!(!span_matches_ignoring_ws(content, &a(6, 6), ""));
        assert!(!span_matches_ignoring_ws(content, &a(3, 2), ""));
    }

    #[test]
    fn test_anchor_holds_exact() {
        let a = |start, end, exact: &str| Anchor {
            rev: String::new(),
            start,
            end,
            exact: exact.to_string(),
            prefix: String::new(),
            suffix: String::new(),
        };
        let content = "the `é` code\n";
        assert!(anchor_holds_exact(content, &a(4, 7, "`é`")));
        // Rendered text (markup stripped) or whitespace changes don't count.
        assert!(!anchor_holds_exact(content, &a(4, 7, "é")));
        assert!(!anchor_holds_exact(content, &a(8, 13, "code ")));
        assert!(!anchor_holds_exact(content, &a(8, 20, "code\n")));
        assert!(!anchor_holds_exact(content, &a(usize::MAX, usize::MAX, "")));
    }

    /// Orphaned suggestions are left as before: pending, ORPHANED, original anchor.
    #[test]
    fn test_reanchor_orphaned_suggestion_unchanged() {
        let exact = "try leaving a comment or a suggestion of your own.";
        let sug = pending_suggestion(exact, 9);
        let updates = reanchor_all_comments(
            std::slice::from_ref(&sug),
            "Intro.\n\nSomething else entirely.\n",
            "new_rev",
        );
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].1, AnchorState::Orphaned);
        assert_eq!(updates[0].0["anchor"], sug["anchor"]);
    }

    /// Re-wrapping the anchored text changes only whitespace, so the
    /// suggestion stays attached.
    #[test]
    fn test_reanchor_suggestion_rewrapped_stays_attached() {
        let exact = "try leaving a comment or a suggestion of your own.";
        let old = format!("Intro.\n\n{exact}\n");
        let sug = pending_suggestion(exact, old.find(exact).unwrap());
        let new_content = old.replace("a comment or", "a comment\nor");

        let updates = reanchor_all_comments(std::slice::from_ref(&sug), &new_content, "new_rev");
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].1, AnchorState::Attached);
        assert_eq!(updates[0].0["anchor"]["rev"], "new_rev");
    }

    /// Comments still follow a fuzzy-matched span, if it changed so little that they
    /// are ATTACHED.
    #[test]
    fn test_reanchor_comment_still_follows_changed_text() {
        let exact = "try leaving a comment or a suggestion of your own.";
        let old = format!("Intro.\n\n{exact}\n");
        let c = active_comment(exact, old.find(exact).unwrap());
        let new_content = old.replace("of your own.", "of your own!");

        let updates = reanchor_all_comments(std::slice::from_ref(&c), &new_content, "new_rev");
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].1, AnchorState::Attached);
        assert_eq!(updates[0].0["anchor"]["rev"], "new_rev");
        assert_ne!(updates[0].0["anchor"]["exact"], exact);
    }

    #[test]
    fn test_reanchor_skips_document_level() {
        let comments = vec![serde_json::json!({
            "id": "c1",
            "type": "comment",
            "status": "active",
            "anchor": null,
            "thread_id": "c1",
            "parent_comment_id": null,
            "contributor": "c7a3f9b2e1d04f6a",
            "body": "general comment",
            "created_at": "2026-01-01T00:00:00Z",
            "last_modified": "2026-01-01T00:00:00Z",
            "resolved_at": null,
            "resolved_by": null,
            "deleted_at": null
        })];

        let updates = reanchor_all_comments(&comments, "hello world\n", "new_rev");
        assert_eq!(updates.len(), 0);
    }

    #[test]
    fn test_reanchor_skips_resolved() {
        let comments = vec![serde_json::json!({
            "id": "c1",
            "type": "comment",
            "status": "resolved",
            "anchor": {
                "rev": "old_rev",
                "start": 0,
                "end": 5,
                "exact": "hello",
                "prefix": "",
                "suffix": ""
            },
            "thread_id": "c1",
            "parent_comment_id": null,
            "contributor": "c7a3f9b2e1d04f6a",
            "body": "resolved comment",
            "created_at": "2026-01-01T00:00:00Z",
            "last_modified": "2026-01-01T00:00:00Z",
            "resolved_at": "2026-01-02T00:00:00Z",
            "resolved_by": "Test",
            "deleted_at": null
        })];

        let updates = reanchor_all_comments(&comments, "hello world\n", "new_rev");
        assert_eq!(updates.len(), 0);
    }

    // -- Tie-breaking tests --

    #[test]
    fn test_tiebreak_closest_to_original() {
        // Two occurrences equidistant from original, pick smallest offset
        assert!(is_better_tiebreak(10, 8, 12)); // 8 is closer (dist 2 vs 2, but 8 < 12)
    }

    #[test]
    fn test_tiebreak_prefer_closer() {
        assert!(is_better_tiebreak(10, 9, 5)); // 9 is closer (dist 1 vs 5)
    }

    // ----- Iterated reanchor tests -----

    #[test]
    fn test_reanchor_iterated_insertions() {
        // Simulate multiple commits, each inserting text before the anchored text.
        // The anchor should track its text through successive re-anchors.
        let anchor = make_anchor("rev1", 7, 12, "world", "Hello, ", "!\n");

        // V2: insert a line before
        let content_v2 = "Prefix line\nHello, world!\n";
        let result1 = reanchor(&anchor, content_v2, "rev2");
        assert_eq!(result1.state, AnchorState::Attached);
        assert_eq!(result1.anchor.exact, "world");
        assert_eq!(result1.anchor.start, 19); // "Prefix line\nHello, " = 19 chars

        // V3: insert another line before (use result1's anchor)
        let content_v3 = "First line\nPrefix line\nHello, world!\n";
        let result2 = reanchor(&result1.anchor, content_v3, "rev3");
        assert_eq!(result2.state, AnchorState::Attached);
        assert_eq!(result2.anchor.exact, "world");
        assert_eq!(result2.anchor.start, 30);

        // V4: edit a distant part, anchor stays put
        let content_v4 = "First line\nPrefix line\nHello, world!\nNew trailing line\n";
        let result3 = reanchor(&result2.anchor, content_v4, "rev4");
        assert_eq!(result3.state, AnchorState::Attached);
        assert_eq!(result3.anchor.exact, "world");
        assert_eq!(result3.anchor.start, 30); // same position
    }

    #[test]
    fn test_reanchor_iterated_text_modification() {
        // Anchor text changes slightly over multiple revisions, going through
        // exact → fuzzy/stale as text drifts.
        let anchor = make_anchor("rev1", 0, 20, "The quick brown fox.", "", " Jumped.");

        // V2: minor typo "quikc" → sim("The quick brown fox.", "The quikc brown fox.")
        // = 1 - 2/20 = 0.90 → STALE (0.80 <= 0.90 < 0.92)
        let content_v2 = "The quikc brown fox. Jumped.\n";
        let r1 = reanchor(&anchor, content_v2, "rev2");
        assert_eq!(r1.state, AnchorState::Stale);
        assert_eq!(r1.anchor.exact, "The quikc brown fox.");

        // V3: further edit from stale anchor. Now "cat" instead of "fox".
        // r1.anchor.exact = "The quikc brown fox."
        // content = "The quikc brown cat."
        // sim = 1 - 3/20 = 0.85 → STALE
        let content_v3 = "The quikc brown cat. Jumped.\n";
        let r2 = reanchor(&r1.anchor, content_v3, "rev3");
        assert_eq!(r2.state, AnchorState::Stale);
    }

    #[test]
    fn test_reanchor_after_merge_text_moved() {
        // Simulate: anchor on "important text" in base document.
        // After a merge, content from another branch is inserted before it.
        let anchor = make_anchor(
            "base",
            13,
            27,
            "important text",
            "Start of doc\n",
            "\nEnd of doc\n",
        );

        // After merge, new content inserted at beginning
        let merged_content =
            "Merged header\nSome new stuff\nStart of doc\nimportant text\nEnd of doc\n";
        let result = reanchor(&anchor, merged_content, "merge_rev");

        assert_eq!(result.state, AnchorState::Attached);
        assert_eq!(result.anchor.exact, "important text");
        // Verify it found the right position (after the merged content)
        let chars: Vec<char> = merged_content.chars().collect();
        let found: String = chars[result.anchor.start..result.anchor.end]
            .iter()
            .collect();
        assert_eq!(found, "important text");
    }

    #[test]
    fn test_reanchor_all_comments_multiple_types() {
        // Test reanchor_all_comments with a mix of comments, suggestions, and edge cases
        let comments = vec![
            // Active comment with anchor
            serde_json::json!({
                "id": "c1", "type": "comment", "status": "active",
                "anchor": {"rev": "old", "start": 0, "end": 5, "exact": "hello", "prefix": "", "suffix": " world"},
                "thread_id": "c1", "parent_comment_id": null,
                "contributor": "abc", "body": "note",
                "created_at": "2026-01-01T00:00:00Z",
                "last_modified": "2026-01-01T00:00:00Z",
                "resolved_at": null, "resolved_by": null, "deleted_at": null
            }),
            // Pending suggestion with anchor
            serde_json::json!({
                "id": "s1", "type": "suggestion", "status": "pending",
                "anchor": {"rev": "old", "start": 6, "end": 11, "exact": "world", "prefix": "hello ", "suffix": "\n"},
                "thread_id": "s1", "parent_comment_id": null,
                "contributor": "abc", "body": "change this",
                "replacement": "universe",
                "created_at": "2026-01-01T00:00:00Z",
                "last_modified": "2026-01-01T00:00:00Z"
            }),
            // Resolved comment — should be skipped
            serde_json::json!({
                "id": "c2", "type": "comment", "status": "resolved",
                "anchor": {"rev": "old", "start": 0, "end": 5, "exact": "hello", "prefix": "", "suffix": ""},
                "thread_id": "c2", "parent_comment_id": null,
                "contributor": "abc", "body": "old",
                "created_at": "2026-01-01T00:00:00Z",
                "last_modified": "2026-01-01T00:00:00Z",
                "resolved_at": "2026-01-02T00:00:00Z", "resolved_by": "abc", "deleted_at": null
            }),
            // Accepted suggestion — should be skipped
            serde_json::json!({
                "id": "s2", "type": "suggestion", "status": "accepted",
                "anchor": {"rev": "old", "start": 0, "end": 5, "exact": "hello", "prefix": "", "suffix": ""},
                "thread_id": "s2", "parent_comment_id": null,
                "contributor": "abc", "body": "done",
                "replacement": "x",
                "created_at": "2026-01-01T00:00:00Z",
                "last_modified": "2026-01-01T00:00:00Z"
            }),
            // Document-level comment — should be skipped
            serde_json::json!({
                "id": "c3", "type": "comment", "status": "active",
                "anchor": null,
                "thread_id": "c3", "parent_comment_id": null,
                "contributor": "abc", "body": "general note",
                "created_at": "2026-01-01T00:00:00Z",
                "last_modified": "2026-01-01T00:00:00Z",
                "resolved_at": null, "resolved_by": null, "deleted_at": null
            }),
        ];

        // Text moved: "prefix hello world\n"
        let new_content = "prefix hello world\n";
        let updates = reanchor_all_comments(&comments, new_content, "new_rev");

        // Should only update c1 (active comment) and s1 (pending suggestion)
        assert_eq!(
            updates.len(),
            2,
            "should update active comment and pending suggestion"
        );

        let c1_update = updates.iter().find(|(v, _)| v["id"] == "c1").unwrap();
        assert_eq!(c1_update.1, AnchorState::Attached);
        assert_eq!(c1_update.0["anchor"]["start"], 7); // "prefix " = 7

        let s1_update = updates.iter().find(|(v, _)| v["id"] == "s1").unwrap();
        assert_eq!(s1_update.1, AnchorState::Attached);
        assert_eq!(s1_update.0["anchor"]["start"], 13); // "prefix hello " = 13
    }

    #[test]
    fn test_zero_length_anchor_follows_context() {
        // Blank line 2 of "# Title\n\nOld line.\n".
        let anchor = make_anchor("rev1", 8, 8, "", "# Title\n", "\nOld line.\n");

        // Context intact but shifted by an inserted line above.
        let result = reanchor(&anchor, "Intro.\n# Title\n\nOld line.\n", "rev2");
        assert_eq!(result.state, AnchorState::Attached);
        assert_eq!(result.anchor.rev, "rev2");
        assert_eq!((result.anchor.start, result.anchor.end), (15, 15));
    }

    #[test]
    fn test_zero_length_anchor_orphaned_when_context_changes() {
        let anchor = make_anchor("rev1", 8, 8, "", "# Title\n", "\nOld line.\n");

        // The heading changed, so offset 8 is now inside it.
        let result = reanchor(&anchor, "# Title longer\n\nOld line.\n", "rev2");
        assert_eq!(result.state, AnchorState::Orphaned);
        assert_eq!(result.anchor.rev, "rev1");
        assert_eq!(result.anchor.start, 8);

        // No context at all can't establish a position, except in an empty
        // document (spec §14 precondition).
        let bare = make_anchor("rev1", 0, 0, "", "", "");
        assert_eq!(
            reanchor(&bare, "text\n", "rev2").state,
            AnchorState::Orphaned
        );
        assert_eq!(reanchor(&bare, "", "rev2").state, AnchorState::Attached);

        // Context longer than the document: no match, no panic.
        let long = make_anchor("rev1", 3, 3, "", "a long prefix", "a long suffix");
        assert_eq!(reanchor(&long, "ab", "rev2").state, AnchorState::Orphaned);
    }

    #[test]
    fn test_zero_length_anchor_repeated_context() {
        // Both blank lines share the block-clamped context "---\n" / "\n---\n".
        let content = "---\n\n---\n\n---\n";
        let second = make_anchor("rev1", 9, 9, "", "---\n", "\n---\n");

        // Unchanged document: stays at its own offset.
        let r = reanchor(&second, content, "rev2");
        assert_eq!(r.state, AnchorState::Attached);
        assert_eq!(r.anchor.start, 9);

        // Shifted by a non-ASCII line above: the stored offset no longer
        // matches and two positions do, so it can't be placed safely.
        let shifted = format!("\u{e9}t\u{e9}\n{}", content);
        assert_eq!(
            reanchor(&second, &shifted, "rev2").state,
            AnchorState::Orphaned
        );

        // Shifted, but the context is unique: follows it (USV offsets).
        let anchor = make_anchor("rev1", 8, 8, "", "# Title\n", "\nOld line.\n");
        let r = reanchor(&anchor, "\u{e9}t\u{e9}\n# Title\n\nOld line.\n", "rev2");
        assert_eq!(r.state, AnchorState::Attached);
        assert_eq!(r.anchor.start, 12);
        assert_eq!(r.anchor.prefix, "# Title\n");
    }

    #[test]
    fn test_zero_length_anchor_survives_neighbouring_edits_across_hops() {
        let anchor = make_anchor("rev1", 8, 8, "", "# Title\n", "\nOld line.\n");

        // Hop 1: a paragraph is added below; context unchanged.
        let r1 = reanchor(&anchor, "# Title\n\nOld line.\n\nMore.\n", "rev2");
        assert_eq!(r1.state, AnchorState::Attached);

        // Hop 2: that later paragraph is edited; the blank line still resolves.
        let r2 = reanchor(&r1.anchor, "# Title\n\nOld line.\n\nChanged.\n", "rev3");
        assert_eq!(r2.state, AnchorState::Attached);
        assert_eq!(r2.anchor.start, 8);
    }

    #[test]
    fn test_reanchor_all_skips_unchanged_orphaned_records() {
        let comments = vec![serde_json::json!({
            "id": "s1", "type": "suggestion", "status": "pending",
            "anchor": {"rev": "old", "start": 0, "end": 5, "exact": "hello", "prefix": "", "suffix": "\n"},
            "replacement": "bye",
            "last_modified": "2026-01-01T00:00:00Z"
        })];

        let first = reanchor_all_comments(&comments, "unrelated\n", "new_rev");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].1, AnchorState::Orphaned);
        assert_eq!(first[0].0["anchor"]["rev"], "old");

        // Re-running with the stored orphaned record (still on "old") writes nothing.
        let stored = vec![first[0].0.clone()];
        assert!(reanchor_all_comments(&stored, "unrelated\n", "newer_rev").is_empty());
    }

    /// A comment is only rewritten if its context doesn't fit any more, and a suggestion
    /// always, as it can only be applied to the revision its anchor names.
    #[test]
    fn test_reanchor_unchanged_position_advances_suggestion_and_outdated_comment() {
        let comments = vec![
            serde_json::json!({
                "id": "c1", "type": "comment", "status": "active",
                "anchor": {"rev": "old", "start": 0, "end": 5, "exact": "hello", "prefix": "", "suffix": " world"},
                "anchor_state": "attached",
                "last_modified": "2026-01-01T00:00:00Z"
            }),
            serde_json::json!({
                "id": "s1", "type": "suggestion", "status": "pending",
                "anchor": {"rev": "old", "start": 6, "end": 11, "exact": "world", "prefix": "hello ", "suffix": "\n"},
                "anchor_state": "attached",
                "replacement": "universe",
                "last_modified": "2026-01-01T00:00:00Z"
            }),
        ];

        // Text appended after the anchors: neither position moves.
        let updates = reanchor_all_comments(&comments, "hello world\nMore.\n", "new_rev");

        assert_eq!(updates.len(), 1, "only the suggestion should be rewritten");
        assert_eq!(updates[0].0["id"], "s1");
        assert_eq!(updates[0].1, AnchorState::Attached);
        assert_eq!(updates[0].0["anchor"]["rev"], "new_rev");
        assert_eq!(updates[0].0["anchor"]["start"], 6);

        // Re-running against the same revision is a no-op.
        let advanced = vec![comments[0].clone(), updates[0].0.clone()];
        assert!(reanchor_all_comments(&advanced, "hello world\nMore.\n", "new_rev").is_empty());

        // The text after the comment changes: it stays where it is, with the new context.
        let text = "hello there\nMore.\n";
        let updates = reanchor_all_comments(&comments[..1], text, "new_rev");
        let mut expected = comments[0].clone();
        expected["anchor"]["rev"] = "new_rev".into();
        expected["anchor"]["suffix"] = " there\nMore.\n".into();
        // `last_modified` too is as it was.
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0], (expected.clone(), AnchorState::Attached));

        // From then on, it is again left alone until that changes.
        for text in [text, "hello there\nMore.\n\n# Other\n"] {
            assert!(reanchor_all_comments(&[expected.clone()], text, "newer").is_empty());
        }
    }

    /// What is stored can never fit after more than 64 spaces, as it doesn't show that
    /// there is text before them. Storing the same again for each commit is of no use.
    #[test]
    fn context_that_would_not_fit_either_is_not_stored() {
        let text = format!("One{}Two.\n", " ".repeat(70));
        let mut comment = active_comment("Two", 73);
        comment["anchor"]["prefix"] = " ".repeat(64).into();
        comment["anchor"]["suffix"] = ".\n".into();
        let anchor: Anchor = serde_json::from_value(comment["anchor"].clone()).unwrap();
        let fit = StoredContext::new(&anchor).fit(&NewText::new(&text), 73, 76);
        assert!(fit.after && !fit.before);
        assert!(reanchor_all_comments(&[comment], &text, "new_rev").is_empty());
    }

    #[test]
    fn test_reanchor_all_comments_renders_markdown_plaintext_once_per_batch() {
        // Regression test: `markdown_plaintext_ws_map(new_content)` is
        // the expensive step-2c Markdown render. Before this fix it lived
        // inside `reanchor()` and ran once per anchor that reached step 2c,
        // i.e. O(anchors × document_size) per commit. With N anchors all
        // needing step 2c in the same batch, the render must happen exactly
        // once — not N times.
        const N: usize = 25;

        let mut paragraphs = Vec::new();
        let mut comments = Vec::new();
        for i in 0..N {
            let source = format!("Paragraph **number {i}** has *unique* rendered text here.");
            let rendered = format!("Paragraph number {i} has unique rendered text here.");
            paragraphs.push(source);

            comments.push(serde_json::json!({
                "id": format!("c{i}"),
                "type": "comment",
                "status": "active",
                "anchor": {
                    // Deliberately wrong stale position/rev so steps 1 and 2
                    // (byte-exact) both miss, and 2b (whitespace-only) also
                    // misses since the anchor text has no `**`/`*` markers —
                    // forcing every anchor through to step 2c.
                    "rev": "old_rev",
                    "start": 0,
                    "end": rendered.chars().count(),
                    "exact": rendered,
                    "prefix": "",
                    "suffix": ""
                },
                "thread_id": format!("c{i}"),
                "parent_comment_id": null,
                "contributor": "abc",
                "body": "test",
                "created_at": "2026-01-01T00:00:00Z",
                "last_modified": "2026-01-01T00:00:00Z",
                "resolved_at": null, "resolved_by": null, "deleted_at": null
            }));
        }
        let new_content = paragraphs.join("\n\n");

        MARKDOWN_PLAINTEXT_RENDER_COUNT.with(|c| c.set(0));
        let updates = reanchor_all_comments(&comments, &new_content, "new_rev");
        let render_count = MARKDOWN_PLAINTEXT_RENDER_COUNT.with(|c| c.get());

        assert_eq!(updates.len(), N, "every anchor should resolve via step 2c");
        for (obj, state) in &updates {
            assert_eq!(*state, AnchorState::Attached);
            let _ = obj;
        }
        assert_eq!(
            render_count, 1,
            "markdown_plaintext_ws_map should render new_content exactly once per batch, not once per anchor"
        );
    }

    #[test]
    fn test_reanchor_all_comments_decodes_the_text_only_if_an_anchor_needs_it() {
        let comment = |status: &str, rev: &str| {
            let anchor = make_anchor(rev, 0, 5, "Hello", "", " world");
            serde_json::json!({ "id": "c", "type": "comment", "status": status, "anchor": anchor })
        };
        let mut on_document = comment("active", "r1");
        on_document["anchor"] = serde_json::Value::Null;
        let count = |comments: &[serde_json::Value]| {
            NEW_TEXT_COUNT.with(|c| c.set(0));
            reanchor_all_comments(comments, "Hello world\n", "r2");
            NEW_TEXT_COUNT.with(|c| c.get())
        };
        assert_eq!(count(&[]), 0);
        assert_eq!(
            count(&[
                comment("resolved", "r1"),
                on_document,
                comment("active", "r2"),
            ]),
            0
        );
        assert_eq!(
            count(&[comment("active", "r1"), comment("active", "r0")]),
            1
        );
    }

    #[test]
    fn test_reanchor_iterated_through_multiple_merges() {
        // Simulate anchoring through a series of merge results where
        // content shifts repeatedly.
        let anchor = make_anchor("r1", 0, 11, "Hello World", "", "\nMore text\n");

        // After merge 1: content shifted right
        let after_merge1 = "NEW LINE\nHello World\nMore text\n";
        let r1 = reanchor(&anchor, after_merge1, "m1");
        assert_eq!(r1.state, AnchorState::Attached);
        assert_eq!(r1.anchor.exact, "Hello World");

        // After merge 2: more content added
        let after_merge2 = "FIRST\nNEW LINE\nHello World\nMore text\nEXTRA\n";
        let r2 = reanchor(&r1.anchor, after_merge2, "m2");
        assert_eq!(r2.state, AnchorState::Attached);
        assert_eq!(r2.anchor.exact, "Hello World");

        // After merge 3: content before anchor changes significantly
        let after_merge3 = "Completely different header\nHello World\nMore text\nEXTRA\n";
        let r3 = reanchor(&r2.anchor, after_merge3, "m3");
        assert_eq!(r3.state, AnchorState::Attached);
        assert_eq!(r3.anchor.exact, "Hello World");

        // Verify final position is correct
        let chars: Vec<char> = after_merge3.chars().collect();
        let found: String = chars[r3.anchor.start..r3.anchor.end].iter().collect();
        assert_eq!(found, "Hello World");
    }

    // -- step 4 reference implementation --

    /// The original step-4 implementation: one banded Levenshtein per
    /// (offset, length) candidate, pruned against the best similarity so far.
    /// Kept as the reference that [`step4_fuzzy_search`] must agree with.
    fn step4_fuzzy_search_reference(
        anchor: &Anchor,
        new_rev: &str,
        new_chars: &[char],
        exact_chars: &[char],
        doc_len: usize,
    ) -> ReanchorResult {
        let exact_len = exact_chars.len();

        let window_start = anchor.start.saturating_sub(500);
        let window_end = std::cmp::min(doc_len, anchor.start.saturating_add(exact_len + 500));

        if window_start >= window_end {
            return ReanchorResult {
                state: AnchorState::Orphaned,
                anchor: anchor.clone(),
            };
        }

        let min_len = ((exact_len as f64 * 0.8).floor()) as usize;
        let max_len = ((exact_len as f64 * 1.2).ceil()) as usize;

        // Ensure we have valid length bounds
        let min_len = std::cmp::max(min_len, 1);

        let mut best_sim = f64::NEG_INFINITY;
        let mut best_start: usize = 0;
        let mut best_len: usize = 0;
        let mut best_chars: &[char] = &[];
        let mut seeded_start: Option<usize> = None;

        // Reused across every similarity_chars_bounded call below, so the hot loop
        // allocates its DP buffers once per step4_fuzzy_search invocation, not once
        // per candidate.
        let mut scratch = LevenshteinScratch::default();

        // Seed the bound with the on-position candidate (same offset/length as the
        // original anchor) so the loop below can prune aggressively from the start.
        if exact_len >= min_len
            && exact_len <= max_len
            && anchor.start >= window_start
            && anchor.start.saturating_add(exact_len) <= window_end
        {
            let candidate = &new_chars[anchor.start..anchor.start + exact_len];
            // `floor_sim = NEG_INFINITY` clamps to 0.0 inside similarity_chars_bounded,
            // which sets max_dist = max_len — i.e. an unbounded, exact computation.
            // We need the true similarity here since it becomes the initial best_sim.
            let sim =
                similarity_chars_bounded(exact_chars, candidate, f64::NEG_INFINITY, &mut scratch);
            best_sim = sim;
            best_start = anchor.start;
            best_len = exact_len;
            best_chars = candidate;
            seeded_start = Some(anchor.start);
        }

        for l in min_len..=max_len {
            if l > window_end - window_start {
                continue;
            }
            for i in window_start..=(window_end - l) {
                // Already scored as the seed candidate above; skip the redundant call.
                if l == exact_len && seeded_start == Some(i) {
                    continue;
                }
                let candidate = &new_chars[i..i + l];

                let sim = similarity_chars_bounded(
                    exact_chars,
                    candidate,
                    best_sim.max(0.80),
                    &mut scratch,
                );
                if !sim.is_finite() {
                    continue;
                }

                // Tie-breaking per Section 14.6
                let is_better = sim > best_sim
                    || (sim == best_sim
                        && is_better_fuzzy_tiebreak_chars(
                            anchor.start,
                            i,
                            best_start,
                            candidate,
                            best_chars,
                        ));

                if is_better {
                    best_sim = sim;
                    best_start = i;
                    best_len = l;
                    best_chars = candidate;
                }
            }
        }

        let best_text: String = best_chars.iter().collect();

        if best_sim < 0.80 {
            return ReanchorResult {
                state: AnchorState::Orphaned,
                anchor: anchor.clone(),
            };
        }

        let state = if best_sim >= 0.92 {
            AnchorState::Attached
        } else {
            AnchorState::Stale
        };

        let end = best_start + best_len;
        ReanchorResult {
            state,
            anchor: Anchor {
                rev: new_rev.to_string(),
                start: best_start,
                end,
                exact: best_text,
                prefix: extract_prefix(new_chars, best_start),
                suffix: extract_suffix(new_chars, end),
            },
        }
    }

    // -- PrefixLevenshtein: differential test against strsim --

    /// Deterministic xorshift PRNG so these tests need no extra dependency.
    struct XorShift(u64);
    impl XorShift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    #[test]
    fn test_prefix_levenshtein_matches_strsim_for_every_prefix() {
        let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
        // Small alphabets force many matches; lengths straddle the 64-bit
        // block boundaries.
        let alphabets: [&[char]; 3] = [
            &['a', 'b'],
            &['a', 'b', 'c', 'd'],
            &['x', 'é', '日', ' ', 'y'],
        ];
        let mut lengths: Vec<usize> = vec![1, 2, 63, 64, 65, 127, 128, 129, 200];
        lengths.extend((0..20).map(|_| 1 + rng.below(150)));
        for alphabet in alphabets {
            for &m in &lengths {
                let pattern: Vec<char> = (0..m)
                    .map(|_| alphabet[rng.below(alphabet.len())])
                    .collect();
                // Text drawn from a superset, so some chars are absent from the pattern.
                let text: Vec<char> = (0..1 + rng.below(2 * m + 10))
                    .map(|_| {
                        if rng.below(10) == 0 {
                            'Z'
                        } else {
                            alphabet[rng.below(alphabet.len())]
                        }
                    })
                    .collect();
                let mut lev = PrefixLevenshtein::new(&pattern);
                let classes: Vec<usize> = text.iter().map(|&c| lev.class_of(c)).collect();
                let mut seen = 0;
                lev.for_each_prefix(&classes, |j, dist| {
                    seen += 1;
                    assert_eq!(j, seen);
                    let want = strsim::generic_levenshtein(&pattern, &text[..j].to_vec());
                    assert_eq!(dist, want, "pattern={pattern:?} text={:?}", &text[..j]);
                });
                assert_eq!(seen, text.len());
                // The state resets between calls.
                lev.for_each_prefix(&classes[..1], |_, dist| {
                    assert_eq!(
                        dist,
                        strsim::generic_levenshtein(&pattern, &text[..1].to_vec())
                    );
                });
            }
        }
    }

    /// Asserts step 4 returns `want` with the scan chosen by cost and with each
    /// scan forced, and returns the cost-chosen result.
    fn assert_step4_matches(
        anchor: &Anchor,
        new_chars: &[char],
        exact_chars: &[char],
        want: &ReanchorResult,
        case: &str,
    ) -> ReanchorResult {
        let want_json = serde_json::to_value(&want.anchor).unwrap();
        let mut results = Vec::new();
        for force in [None, Some(Step4Scan::BitParallel), Some(Step4Scan::Banded)] {
            let got = step4_fuzzy_search_with(anchor, new_chars, "r2", exact_chars, force);
            assert_eq!(
                got.state, want.state,
                "{case}, scan {force:?}, anchor {anchor:?}"
            );
            assert_eq!(
                serde_json::to_value(&got.anchor).unwrap(),
                want_json,
                "{case}, scan {force:?}, anchor {anchor:?}"
            );
            results.push(got);
        }
        results.swap_remove(0)
    }

    /// Long, barely changed anchor: the bit-parallel scan would
    /// need ~470M word steps here, so the cost estimate must pick the
    /// banded scan, whose seeded band is 3 wide.
    #[test]
    fn test_step4_long_barely_changed_anchor_uses_banded_scan() {
        let mut exact = "a".repeat(2_500);
        exact.push('X');
        exact.push_str(&"a".repeat(2_499));
        let exact_chars: Vec<char> = exact.chars().collect();
        let doc = "a".repeat(6_000);
        let new_chars: Vec<char> = doc.chars().collect();
        let anchor = make_anchor("r1", 500, 500 + exact_chars.len(), &exact, "", "");

        let window = Step4Window {
            start: 0,
            end: new_chars.len(),
            min_len: 4_000,
            max_len: 6_000,
        };
        let mut scratch = LevenshteinScratch::default();
        let seed = step4_seed(&anchor, &new_chars, &exact_chars, &window, &mut scratch);
        assert_eq!(seed, Some(1.0 - 1.0 / 5_000.0));
        assert_eq!(
            choose_step4_scan(&exact_chars, &window, seed),
            Step4Scan::Banded
        );

        // Checks the scan that ran, not the time it took, which depends on
        // the machine's load.
        LAST_STEP4_SCAN.with(|s| s.set(None));
        let result = step4_fuzzy_search(&anchor, &new_chars, "r2", &exact_chars);
        assert_eq!(LAST_STEP4_SCAN.with(|s| s.get()), Some(Step4Scan::Banded));
        assert_eq!(result.state, AnchorState::Attached);
        assert_eq!(result.anchor.start, 500);

        // Same answer as the reference and the forced banded scan (the forced
        // bit-parallel scan would add seconds here).
        let want =
            step4_fuzzy_search_reference(&anchor, "r2", &new_chars, &exact_chars, new_chars.len());
        let banded = step4_fuzzy_search_with(
            &anchor,
            &new_chars,
            "r2",
            &exact_chars,
            Some(Step4Scan::Banded),
        );
        for got in [&result, &banded] {
            assert_eq!(got.state, want.state);
            assert_eq!(
                serde_json::to_value(&got.anchor).unwrap(),
                serde_json::to_value(&want.anchor).unwrap()
            );
        }
    }

    /// `step4_seed` returns the exact similarity whenever it is at least 0.80,
    /// and `None` otherwise. Lengths 45, 165 and 650 put the 0.80 cap past each
    /// widening step (8, 32, 128).
    #[test]
    fn test_step4_seed_matches_unbounded_similarity() {
        let mut rng = XorShift(0x5EED_5EED_5EED_5EED);
        let alphabet = ['a', 'b', 'c'];
        let mut scratch = LevenshteinScratch::default();
        for m in [1, 5, 45, 165, 650] {
            for _ in 0..40 {
                let exact: Vec<char> = (0..m).map(|_| alphabet[rng.below(3)]).collect();
                let mut cand = exact.clone();
                for _ in 0..rng.below(m / 3 + 2) {
                    let pos = rng.below(cand.len());
                    cand[pos] = alphabet[rng.below(3)];
                }
                // The seed candidate is `doc[start..start + m]`, so pad around it.
                let mut doc = vec!['z'; 3];
                doc.extend(&cand);
                doc.extend(['z'; 3]);
                let anchor = make_anchor("r1", 3, 3 + m, &exact.iter().collect::<String>(), "", "");
                let window = Step4Window {
                    start: 0,
                    end: doc.len(),
                    min_len: 1,
                    max_len: 2 * m,
                };
                let got = step4_seed(&anchor, &doc, &exact, &window, &mut scratch);
                let want = similarity(
                    &exact.iter().collect::<String>(),
                    &cand.iter().collect::<String>(),
                );
                if want >= 0.80 {
                    assert_eq!(got, Some(want), "m={m}");
                } else {
                    assert_eq!(got, None, "m={m}, sim={want}");
                }
            }
        }
    }

    /// A window too short for any candidate orphans before building the
    /// bit-parallel mask table (a long anchor of distinct chars
    /// would otherwise allocate hundreds of MiB for nothing).
    #[test]
    fn test_step4_no_room_for_any_candidate_orphans_without_scanning() {
        let exact: String = (0..65_536u32)
            .filter_map(|n| char::from_u32(0x4E00 + n % 20_000 + (n / 20_000) * 0x10000))
            .collect();
        let exact_chars: Vec<char> = exact.chars().collect();
        let anchor = make_anchor("r1", 0, exact_chars.len(), &exact, "", "");
        let result = step4_fuzzy_search(&anchor, &['a'], "r2", &exact_chars);
        assert_eq!(result.state, AnchorState::Orphaned);
        assert_eq!(result.anchor.exact, exact);
    }

    /// Anchors whose mask table would exceed `MAX_PEQ_WORDS` use the banded scan.
    #[test]
    fn test_step4_huge_mask_table_uses_banded_scan() {
        let exact_chars: Vec<char> = (0..65_536u32)
            .filter_map(|n| char::from_u32(0x4E00 + n % 20_000 + (n / 20_000) * 0x10000))
            .collect();
        let window = Step4Window {
            start: 0,
            end: 100_000,
            min_len: 52_428,
            max_len: 78_644,
        };
        assert_eq!(
            choose_step4_scan(&exact_chars, &window, None),
            Step4Scan::Banded
        );
    }

    // -- step 4: new implementation agrees with the reference on a large fixture --

    /// Takes `per_edit` anchors with lengths in `lens` from across `original`
    /// (the spec, a ~120 KB real document, or a slice of it), edits it the ways that send anchors to
    /// step 4 (word substitutions, an insertion that shifts every offset,
    /// punctuation removal), and checks the new step 4 returns exactly what the
    /// reference did: state, offsets, exact text and context. Returns how many
    /// cases ended in each state.
    fn compare_step4_on_spec_fixture(
        seed: u64,
        per_edit: usize,
        lens: std::ops::Range<usize>,
        original: &str,
    ) -> std::collections::HashMap<String, usize> {
        let orig_chars: Vec<char> = original.chars().collect();

        let edits: Vec<String> = vec![
            original.replace("the ", "a "),
            original.replace(" is ", " was "),
            format!(
                "An inserted opening paragraph that moves every offset.\n\n{}",
                original.replace("revision", "rev")
            ),
            original.replace("anchor", "anker").replace(", ", " "),
            original.replace("ing ", "in "),
        ];

        let mut rng = XorShift(seed);
        let mut outcomes = std::collections::HashMap::new();
        for (edit_idx, edited) in edits.iter().enumerate() {
            let new_chars: Vec<char> = edited.chars().collect();
            for _ in 0..per_edit {
                let len = lens.start + rng.below(lens.end - lens.start);
                let start = rng.below(orig_chars.len() - len);
                let exact_chars = &orig_chars[start..start + len];
                let anchor = Anchor {
                    rev: "r1".to_string(),
                    start,
                    end: start + len,
                    exact: exact_chars.iter().collect(),
                    prefix: extract_prefix(&orig_chars, start),
                    suffix: extract_suffix(&orig_chars, start + len),
                };
                let want = step4_fuzzy_search_reference(
                    &anchor,
                    "r2",
                    &new_chars,
                    exact_chars,
                    new_chars.len(),
                );
                let got = assert_step4_matches(
                    &anchor,
                    &new_chars,
                    exact_chars,
                    &want,
                    &format!("edit {edit_idx}"),
                );
                *outcomes.entry(format!("{:?}", got.state)).or_insert(0) += 1;
            }
        }
        outcomes
    }

    /// A frozen copy of the spec used as a realistic Markdown
    /// corpus. It's a copy rather than the live spec so that editing the spec
    /// doesn't change which anchors the seeded tests below sample.
    const SPEC: &str = include_str!("../tests/fixtures/reanchor-step4-corpus.md");

    /// Multi-block (> 64 USV) anchors against the reference, on a slice of the
    /// spec small enough for debug builds.
    #[test]
    fn test_step4_matches_reference_multi_block_small_doc() {
        let end = SPEC.char_indices().nth(1500).unwrap().0;
        let outcomes = compare_step4_on_spec_fixture(0x0005_EED0_F661, 2, 65..200, &SPEC[..end]);
        assert_eq!(outcomes.values().sum::<usize>(), 10);
    }

    /// Re-anchoring results must not change with the bit-parallel speed-up. Short and
    /// medium anchors keep the slow reference fast enough for debug builds;
    /// see the ignored test below for long ones.
    #[test]
    fn test_step4_matches_reference_on_large_fixture() {
        let outcomes = compare_step4_on_spec_fixture(0x1234_5678_9ABC_DEF1, 12, 4..64, SPEC);
        assert_eq!(outcomes.values().sum::<usize>(), 60);
        for state in ["Attached", "Stale", "Orphaned"] {
            assert!(
                outcomes.contains_key(state),
                "no {state} case; outcomes {outcomes:?}"
            );
        }
    }

    /// Long anchors spanning several 64-bit blocks. The reference takes
    /// minutes on these in a debug build, so run this one in release:
    /// `cargo test --release -p verso-core --lib -- --ignored step4_matches_reference_long`
    #[test]
    #[ignore = "slow in debug builds; run with --release"]
    fn test_step4_matches_reference_long_anchors() {
        let outcomes = compare_step4_on_spec_fixture(0x0BAD_F00D_DEAD_BEEF, 16, 64..320, SPEC);
        assert_eq!(outcomes.values().sum::<usize>(), 80);
        for state in ["Attached", "Orphaned"] {
            assert!(
                outcomes.contains_key(state),
                "no {state} case; outcomes {outcomes:?}"
            );
        }
    }

    /// Edge cases near the document bounds and tiny anchors, compared with
    /// the reference exhaustively over every start offset of a short document.
    #[test]
    fn test_step4_matches_reference_at_bounds() {
        let docs = [
            "",
            "a",
            "ab ab ab",
            "hello world, hello there, help!",
            "日本語のテキスト、日本語です",
        ];
        let exacts = ["a", "ab", "hello", "helo wrld", "日本", "zzz", "abab"];
        for doc in docs {
            let new_chars: Vec<char> = doc.chars().collect();
            for exact in exacts {
                let exact_chars: Vec<char> = exact.chars().collect();
                for start in 0..new_chars.len() + 3 {
                    let anchor = make_anchor("r1", start, start + exact_chars.len(), exact, "", "");
                    let want = step4_fuzzy_search_reference(
                        &anchor,
                        "r2",
                        &new_chars,
                        &exact_chars,
                        new_chars.len(),
                    );
                    assert_step4_matches(
                        &anchor,
                        &new_chars,
                        &exact_chars,
                        &want,
                        &format!("doc {doc:?}"),
                    );
                }
            }
        }
    }

    // -- bounded_levenshtein: differential test against unbounded strsim --

    #[test]
    fn test_bounded_levenshtein_matches_unbounded() {
        let cases: Vec<(&str, &str)> = vec![
            ("hello", "hello"),
            ("hello", "hallo"),
            ("hello", ""),
            ("", ""),
            ("kitten", "sitting"),
            ("abcdefgh", "abcxefgh"),
            ("abcdefgh", "hgfedcba"),
            ("aaaaaaaaaa", "aaaaaaaaab"),
            ("The quick brown fox", "The quick brown fox jumps"),
            ("The quick brown fox", "A slow purple hen"),
        ];

        for (a, b) in cases {
            let a_chars: Vec<char> = a.chars().collect();
            let b_chars: Vec<char> = b.chars().collect();
            let true_dist = strsim::generic_levenshtein(&a_chars, &b_chars);

            let mut scratch = LevenshteinScratch::default();
            for max_dist in 0..=(true_dist + 2) {
                let result = bounded_levenshtein(&a_chars, &b_chars, max_dist, &mut scratch);
                if max_dist >= true_dist {
                    assert_eq!(
                        result,
                        Some(true_dist),
                        "a={a:?} b={b:?} max_dist={max_dist} true_dist={true_dist}"
                    );
                } else {
                    assert_eq!(
                        result, None,
                        "a={a:?} b={b:?} max_dist={max_dist} true_dist={true_dist}"
                    );
                }
            }
        }
    }

    // -- Performance regression: long anchors must not fall into cubic fuzzy search --

    #[test]
    fn test_step4_fuzzy_search_long_anchor_does_little_work() {
        // Regression test: a long `exact` anchor whose surrounding content
        // shifted just enough to miss step 1/2/3 previously took tens of seconds in
        // step4_fuzzy_search. Checks the scan that ran and the work it did, not
        // the time it took, which depends on the machine's load.
        let paragraph = "Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do eiusmod tempor incididunt ut labore et dolore magna aliqua. ";
        let paragraph_len = paragraph.chars().count();
        let repeats = 16_000_usize.div_ceil(paragraph_len);
        let doc = paragraph.repeat(repeats);
        let doc_chars: Vec<char> = doc.chars().collect();

        let anchor_start = 5000;
        let exact_len = 700;
        let mut exact_chars: Vec<char> = doc_chars[anchor_start..anchor_start + exact_len].to_vec();
        // Mutate one char in the middle so this text no longer appears verbatim
        // anywhere in the document, forcing step 4 (fuzzy search) to run.
        exact_chars[exact_len / 2] = 'X';
        let exact: String = exact_chars.into_iter().collect();

        let anchor = make_anchor(
            "rev1",
            anchor_start,
            anchor_start + exact_len,
            &exact,
            "",
            "",
        );

        LAST_STEP4_SCAN.with(|s| s.set(None));
        LEVENSHTEIN_CELLS.with(|c| c.set(0));
        let result = reanchor(&anchor, &doc, "rev2");

        assert_eq!(LAST_STEP4_SCAN.with(|s| s.get()), Some(Step4Scan::Banded));
        // About 140,000. Scoring every candidate in full takes over 100 billion.
        let cells = LEVENSHTEIN_CELLS.with(|c| c.get());
        assert!(cells < 1_000_000, "step 4 filled {cells} cells");
        assert_ne!(result.state, AnchorState::Orphaned);
    }

    #[test]
    fn test_step2_resolves_long_hard_wrapped_anchor_without_fuzzy_search() {
        // Regression test: comments/suggestions capture `exact` from
        // rendered DOM text, where hard-wrapped source lines are joined by a
        // single space. A byte-exact search of that text against the raw
        // (hard-wrapped) Markdown source finds nothing, so every such anchor
        // fell through to the expensive step4_fuzzy_search on every commit,
        // even though the text is present verbatim modulo whitespace. Step 2
        // must resolve this case directly and never reach step 4.
        let line = "consectetur adipiscing elit sed do eiusmod tempor incididunt ut labore";
        let num_lines = 10; // ~600+ chars once joined, well over the fuzzy window budget
        let hard_wrapped_source: String = std::iter::repeat_n(line, num_lines)
            .collect::<Vec<_>>()
            .join("\n");
        let rendered_exact: String = std::iter::repeat_n(line, num_lines)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(rendered_exact.chars().count() >= 600);

        let old_content = format!("# Title\n\n{hard_wrapped_source}\n");
        let anchor_start = old_content.find(line).unwrap();
        let anchor = make_anchor(
            "rev1",
            anchor_start,
            anchor_start + rendered_exact.chars().count(),
            &rendered_exact,
            "",
            "",
        );

        // Shift offsets, mimicking the reported "move title into YAML
        // frontmatter" edit: everything after the insertion point moves, so
        // step 1 (exact position match) also misses.
        let new_content = format!("---\ntitle: Title\n---\n\n{hard_wrapped_source}\n");

        LAST_STEP4_SCAN.with(|s| s.set(None));
        let result = reanchor(&anchor, &new_content, "rev2");

        assert_eq!(LAST_STEP4_SCAN.with(|s| s.get()), None, "reached step 4");
        assert_eq!(result.state, AnchorState::Attached);
        // Step 2b leaves `exact` as the anchor's original rendered text
        // (spec 14.2b); step 4 would instead rewrite `exact` to the
        // best-matching source span.
        assert_eq!(result.anchor.exact, rendered_exact);
        let resolved_start = result.anchor.start;
        let resolved_end = result.anchor.end;
        let resolved: String = new_content
            .chars()
            .skip(resolved_start)
            .take(resolved_end - resolved_start)
            .collect();
        assert_eq!(resolved, hard_wrapped_source);
    }

    #[test]
    fn test_step2c_resolves_long_anchor_with_stripped_markdown_and_hard_wraps() {
        // Regression test: real comment anchors capture `exact` from
        // *rendered* DOM text, which strips inline Markdown syntax (bold,
        // emphasis, ...) in addition to joining hard-wrapped lines. Step 2b's
        // whitespace-only normalization still finds zero matches here
        // since the source retains `**`/`*` markers the rendered text never
        // had, so this anchor kept falling through to the slow step 4 fuzzy
        // search (the real ~31s hang) even with step 2b in place. This must
        // resolve via step 2 (not step 4).
        let line_src = "consectetur **adipiscing** elit sed do *eiusmod* tempor incididunt ut";
        let line_rendered = "consectetur adipiscing elit sed do eiusmod tempor incididunt ut";
        let num_lines = 10; // well over the 600-char threshold and the fuzzy window budget
        let hard_wrapped_source: String = std::iter::repeat_n(line_src, num_lines)
            .collect::<Vec<_>>()
            .join("\n");
        let rendered_exact: String = std::iter::repeat_n(line_rendered, num_lines)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(rendered_exact.chars().count() >= 600);

        let old_content = format!("# Title\n\n{hard_wrapped_source}\n");
        let anchor_start = old_content.find(line_src).unwrap();
        let anchor = make_anchor(
            "rev1",
            anchor_start,
            anchor_start + rendered_exact.chars().count(),
            &rendered_exact,
            "",
            "",
        );

        // Shift offsets, mimicking the reported "move title into YAML
        // frontmatter" edit: everything after the insertion point moves, so
        // step 1 (exact position match) also misses.
        let new_content = format!("---\ntitle: Title\n---\n\n{hard_wrapped_source}\n");

        LAST_STEP4_SCAN.with(|s| s.set(None));
        let result = reanchor(&anchor, &new_content, "rev2");

        assert_eq!(LAST_STEP4_SCAN.with(|s| s.get()), None, "reached step 4");
        assert_eq!(result.state, AnchorState::Attached);
        // Step 2c leaves `exact` as the anchor's original rendered text,
        // consistent with step 2b (spec 14.2b); step 4 would instead rewrite
        // `exact` to the best-matching source span.
        assert_eq!(result.anchor.exact, rendered_exact);
        let resolved_start = result.anchor.start;
        let resolved_end = result.anchor.end;
        let resolved: String = new_content
            .chars()
            .skip(resolved_start)
            .take(resolved_end - resolved_start)
            .collect();
        assert_eq!(resolved, hard_wrapped_source);
    }

    /// Re-anchor a DOM-captured `exact` (no inline syntax, block boundaries as
    /// single spaces) against `new_content`, after an edit that shifts it so
    /// step 1 misses, and return the resolved source span.
    fn reanchor_rendered_via_step2c(new_content: &str, exact: &str) -> String {
        // Steps 2 and 2b must miss, or this wouldn't exercise step 2c.
        assert!(!new_content.contains(exact));
        assert!(find_ws_insensitive_matches(new_content, exact).is_empty());
        let anchor = make_anchor("rev1", 0, exact.chars().count(), exact, "", "");
        let result = reanchor(&anchor, new_content, "rev2");
        // It may be STALE, as an anchor without context is taken for a whole block.
        assert_ne!(result.state, AnchorState::Orphaned);
        // Step 4 would rewrite `exact` to the source span; step 2c keeps it.
        assert_eq!(result.anchor.exact, exact);
        new_content
            .chars()
            .skip(result.anchor.start)
            .take(result.anchor.end - result.anchor.start)
            .collect()
    }

    #[test]
    fn test_markdown_plaintext_separates_blocks() {
        let (plain, _) =
            markdown_plaintext_ws_map("Para one:\n\n- Item A\n- Item B\n\nPara two.\n");
        assert_eq!(plain, "Para one: Item A Item B Para two. ");

        let (plain, _) = markdown_plaintext_ws_map("# Head\n\n---\n\n```\ncode\n```\n> quote\n");
        assert_eq!(plain, "Head code quote ");

        let (plain, _) = markdown_plaintext_ws_map("- outer\n  - inner\n");
        assert_eq!(plain, "outer inner ");

        let (plain, _) = markdown_plaintext_ws_map("| a | b |\n|---|---|\n| c | d |\n");
        assert_eq!(plain, "a b c d ");

        // Inline markup adds no separator.
        let (plain, _) = markdown_plaintext_ws_map("a **b** *c* [d](u) `e` ~~f~~\n");
        assert_eq!(plain, "a b c d e f ");
    }

    #[test]
    fn test_markdown_plaintext_adds_no_separator_inside_a_paragraph() {
        // One paragraph using the inline syntax of every `Options` flag the
        // render enables (strikethrough, GFM autolinks, task lists, tables'
        // inline content) plus core inline markup, with no whitespace around
        // any of it: a separator anywhere would show up as a space.
        let (plain, _) = markdown_plaintext_ws_map(
            "a~~b~~c**d**e*f*g[j](u)k[l][r]m`n`o<https://p.q>r![alt](s.png)t<span>u</span>v\\\nw\n\n[r]: x\n",
        );
        assert_eq!(plain, "abcdefgjklmnohttps://p.qrtuv w ");

        let (plain, _) =
            markdown_plaintext_ws_map("- [x] a**b**c\n\n| d~~e~~f | g`h`i |\n|---|---|\n");
        assert_eq!(plain, "abc def ghi ");
    }

    #[test]
    fn test_markdown_plaintext_omits_image_alt_text() {
        let (plain, _) = markdown_plaintext_ws_map("before ![the *alt*](x.png) after\n");
        assert_eq!(plain, "before after ");
    }

    #[test]
    fn test_step2c_resolves_anchor_spanning_paragraph_list_paragraph() {
        let content = "# Title\n\nPara **one**:\n\n- Item A\n- Item B\n\nPara two.\n";
        let resolved = reanchor_rendered_via_step2c(content, "one: Item A Item B Para two");
        assert_eq!(resolved, "one**:\n\n- Item A\n- Item B\n\nPara two");
    }

    #[test]
    fn test_step2c_resolves_anchor_spanning_adjacent_list_items() {
        let content = "Intro.\n\n- First *item*\n- Second `item`\n- Third\n";
        let resolved = reanchor_rendered_via_step2c(content, "item Second item");
        assert_eq!(resolved, "item*\n- Second `item");
    }

    #[test]
    fn test_step2c_resolves_anchor_spanning_table_cells() {
        let content = "Intro.\n\n| **Name** | Value |\n|---|---|\n| foo | `bar` |\n\nAfter.\n";
        let resolved = reanchor_rendered_via_step2c(content, "Name Value foo bar");
        assert_eq!(resolved, "Name** | Value |\n|---|---|\n| foo | `bar");
    }

    #[test]
    fn test_step2c_resolves_anchor_spanning_image() {
        // `getSelection().toString()` drops the image entirely.
        let content = "Intro.\n\nSee **this** ![diagram](d.png) figure.\n";
        let resolved = reanchor_rendered_via_step2c(content, "this figure");
        assert_eq!(resolved, "this** ![diagram](d.png) figure");
    }

    #[test]
    fn test_step2c_span_starting_in_code_excludes_backticks() {
        let content = "Intro.\n\nRun `` a`b `` **now** please.\n";
        let resolved = reanchor_rendered_via_step2c(content, "a`b now please");
        assert_eq!(resolved, "a`b `` **now** please");
    }

    #[test]
    fn test_step2c_span_excludes_edge_whitespace_of_exact() {
        // A DOM selection ending at a block edge often carries the trailing
        // separator; it must not pull the next block's markers into the span.
        let content = "Intro.\n\nEnds **here**\n\n## Next\n";
        let resolved = reanchor_rendered_via_step2c(content, " Ends here ");
        assert_eq!(resolved, "Ends **here");
    }

    #[test]
    fn test_step2c_span_ending_before_image_excludes_it() {
        // The image renders to nothing, so the next output character after
        // `a` is `b`; the span must still end right after `a`.
        let content = "Intro.\n\n**prefix** a![alt](x.png)*b*\n";
        let resolved = reanchor_rendered_via_step2c(content, "prefix a");
        assert_eq!(resolved, "prefix** a");
    }

    #[test]
    fn test_step2c_span_ending_in_entity_covers_whole_entity() {
        let content = "Intro.\n\n**x** a &amp; b\n";
        let resolved = reanchor_rendered_via_step2c(content, "x a &");
        assert_eq!(resolved, "x** a &amp;");
    }

    #[test]
    fn test_step2c_span_ending_inside_multiline_code_stops_there() {
        let content = "Intro.\n\n**prefix** `a\nb` c\n";
        assert_eq!(
            reanchor_rendered_via_step2c(content, "prefix a"),
            "prefix** `a"
        );
        assert_eq!(
            reanchor_rendered_via_step2c(content, "prefix a b"),
            "prefix** `a\nb"
        );
        // The match starts on the code text, not the backtick, whether the
        // continuation line keeps its indentation (a paragraph), loses a
        // container prefix (blockquote, list item), or follows a CRLF.
        for (content, want) in [
            ("Intro.\n\nsee `a\n   b` **c**\n", "b` **c"),
            ("Intro.\n\n> see `a\n> b` **c**\n", "b` **c"),
            ("Intro.\n\n- see `a\n  b` **c**\n", "b` **c"),
            ("Intro.\r\n\r\nsee `a\r\nb` **c**\r\n", "b` **c"),
        ] {
            assert_eq!(
                reanchor_rendered_via_step2c(content, "b c"),
                want,
                "{content:?}"
            );
        }
        let content = "Intro.\n\n> see `a\n> b` c\n";
        assert_eq!(reanchor_rendered_via_step2c(content, "see a"), "see `a");
    }

    #[test]
    fn test_step2c_span_never_splits_multi_char_entity() {
        // `&acE;` decodes to two characters whose UTF-8 is five bytes, the
        // same as the entity's source, but they aren't its source text.
        let content = "Intro.\n\n**x** &acE; y\n";
        let resolved = reanchor_rendered_via_step2c(content, "x \u{223E}");
        assert_eq!(resolved, "x** &acE;");
    }

    #[test]
    fn test_step2c_overlapping_repeats_are_ambiguous() {
        // The render is `"a a a "`: `"a a"` occurs at 0 and, overlapping, at 2,
        // so step 2c must not attach.
        let content = "**a**\n\n**a**\n\n**a**\n";
        let (plain, _) = markdown_plaintext_ws_map(content);
        assert_eq!(plain, "a a a ");
        let anchor = make_anchor("rev1", 0, 3, "a a", "", "");
        let result = reanchor(&anchor, content, "rev2");
        // Before the fix, step 2c attached to the first `a a`.
        assert_ne!(result.state, AnchorState::Attached);
    }

    #[test]
    fn test_step2b_overlapping_repeats_are_ambiguous() {
        assert_eq!(find_ws_insensitive_matches("a\na\na", "a a").len(), 2);
        assert_eq!(find_ws_insensitive_matches("aaa", "aa").len(), 2);
        assert_eq!(find_ws_insensitive_matches("é é", "é").len(), 2);
    }

    #[test]
    fn test_step2c_match_ending_at_block_end_excludes_trailing_newline() {
        let content = "Intro.\n\nEnds **here**\n\nNext.\n";
        let resolved = reanchor_rendered_via_step2c(content, "Ends here");
        assert_eq!(resolved, "Ends **here");
    }

    #[test]
    fn test_step2b_result_keeps_resolving_via_step2b_on_later_commits() {
        // Regression test: spec 14.2b leaves
        // `exact` as the anchor's original (rendered, unwrapped) text rather
        // than the source span's literal whitespace, so an anchor resolved
        // via step 2b never converges to a byte-exact or exact-position
        // match — it re-enters step 2b on every subsequent commit. That's
        // fine (step 2b is cheap), but it should stay stable: repeated
        // commits must keep attaching via step 2b rather than degrading to
        // step 4 or drifting to a different span.
        let line = "consectetur adipiscing elit sed do eiusmod tempor incididunt ut labore";
        let hard_wrapped_source: String =
            std::iter::repeat_n(line, 10).collect::<Vec<_>>().join("\n");
        let rendered_exact: String = std::iter::repeat_n(line, 10).collect::<Vec<_>>().join(" ");

        let old_content = format!("# Title\n\n{hard_wrapped_source}\n");
        let anchor_start = old_content.find(line).unwrap();
        let anchor = make_anchor(
            "rev1",
            anchor_start,
            anchor_start + rendered_exact.chars().count(),
            &rendered_exact,
            "",
            "",
        );

        let content_rev2 = format!("---\ntitle: Title\n---\n\n{hard_wrapped_source}\n");
        let result_rev2 = reanchor(&anchor, &content_rev2, "rev2");
        assert_eq!(result_rev2.state, AnchorState::Attached);
        // exact is left unchanged per spec 14.2b, not converged to the
        // source span's literal (hard-wrapped) whitespace.
        assert_eq!(result_rev2.anchor.exact, rendered_exact);

        // A further, unrelated commit: append a trailing section after the
        // anchored paragraph. Step 1 (exact position) and step 2 (byte-exact)
        // still can't match this anchor, so it must go through step 2b again.
        let content_rev3 = format!("{content_rev2}\n## Appendix\n\nmore text here\n");
        LAST_STEP4_SCAN.with(|s| s.set(None));
        let result_rev3 = reanchor(&result_rev2.anchor, &content_rev3, "rev3");

        assert_eq!(LAST_STEP4_SCAN.with(|s| s.get()), None, "reached step 4");
        assert_eq!(result_rev3.state, AnchorState::Attached);
        assert_eq!(result_rev3.anchor.exact, rendered_exact);
        let resolved: String = content_rev3
            .chars()
            .skip(result_rev3.anchor.start)
            .take(result_rev3.anchor.end - result_rev3.anchor.start)
            .collect();
        assert_eq!(resolved, hard_wrapped_source);
    }

    #[test]
    fn test_step2b_multiple_normalized_matches_falls_through_to_step4() {
        // Regression test: per spec 14.2b, when
        // the whitespace-normalized search finds more than one match, it
        // must not guess — it should fall through to step4_fuzzy_search
        // (same as the zero-match case), which then resolves the ambiguity
        // using position proximity rather than step 2b picking arbitrarily.
        let rendered_exact = "alpha beta gamma delta epsilon zeta eta theta iota kappa";
        // A single extra space (collapses under normalize_ws) keeps this a
        // zero byte-exact / whitespace-only difference from `rendered_exact`.
        let occurrence = rendered_exact.replacen("beta gamma", "beta  gamma", 1);

        let anchor = make_anchor(
            "rev1",
            0,
            rendered_exact.chars().count(),
            rendered_exact,
            "",
            "",
        );

        // Padding far larger than step 4's +/-500 USV window around
        // anchor.start (0), so the second occurrence falls outside it.
        let padding = "zzz ".repeat(400);
        let new_content = format!("{occurrence}\n{padding}\n{occurrence}\n");

        assert_eq!(find_all_exact(&new_content, rendered_exact).len(), 0);
        assert_eq!(
            find_ws_insensitive_matches(&new_content, rendered_exact).len(),
            2
        );

        let result = reanchor(&anchor, &new_content, "rev2");

        assert_eq!(result.state, AnchorState::Attached);
        // Resolved near the in-window (first) occurrence, not the
        // out-of-window duplicate later in the document.
        assert!(
            result.anchor.start < 200,
            "expected step 4 to resolve near the in-window occurrence, got start={}",
            result.anchor.start
        );
        let resolved: String = new_content
            .chars()
            .skip(result.anchor.start)
            .take(result.anchor.end - result.anchor.start)
            .collect();
        assert_eq!(normalize_ws(&resolved), rendered_exact);
    }

    /// UTF-16 length of `s`, as a JS client's `[...str].length`-unaware
    /// `str.length` would report it. Used to simulate the offsets a browser
    /// actually hands to `build_anchor_from_utf16`.
    fn utf16_len(s: &str) -> u32 {
        s.encode_utf16().count() as u32
    }

    #[test]
    fn test_build_anchor_from_utf16_position_match_survives_leading_astral_char() {
        // "😀" is one USV but two UTF-16 code units; a UTF-16-offset builder
        // that didn't convert to USVs would place `start` one too high here,
        // causing step 1 to miss and step 2 to relocate it instead.
        let content = "😀 hello world";
        let byte_start = content.find("world").unwrap();
        let byte_end = byte_start + "world".len();
        let anchor = crate::anchor::build_anchor_from_utf16(
            content,
            "rev1",
            utf16_len(&content[..byte_start]),
            utf16_len(&content[..byte_end]),
        );

        let result = reanchor(&anchor, content, "rev2");

        // Both assertions matter: `Attached` alone also passes for a step-2
        // text-search relocation, which is exactly the silent degradation
        // this regression test is meant to catch.
        assert_eq!(result.state, AnchorState::Attached);
        assert_eq!(result.anchor.start, anchor.start);
    }

    #[test]
    fn test_build_anchor_from_utf16_disambiguates_duplicate_occurrence_via_context() {
        // Two occurrences of "target"; only the USV-correct anchor captures
        // the right prefix ("Y marks ") to disambiguate the second one once
        // step 1's position match is forced to miss.
        let original = "😀 X marks target here, Y marks target there.";
        let byte_start = original.rfind("target").unwrap();
        let byte_end = byte_start + "target".len();
        let anchor = crate::anchor::build_anchor_from_utf16(
            original,
            "rev1",
            utf16_len(&original[..byte_start]),
            utf16_len(&original[..byte_end]),
        );
        assert_eq!(anchor.exact, "target");
        assert!(anchor.prefix.ends_with("Y marks "));

        // Remove the leading emoji so every USV offset shifts by one,
        // forcing step 1 to miss and step 2/3 to disambiguate via context.
        let shifted = "X marks target here, Y marks target there.";
        let result = reanchor(&anchor, shifted, "rev2");

        assert_eq!(result.state, AnchorState::Attached);
        let expected_start = shifted[..shifted.rfind("target").unwrap()].chars().count();
        assert_eq!(result.anchor.start, expected_start);
    }

    /// The state after each of `edits`, committed one after another, of an anchor on
    /// the only `exact` in `text`.
    fn states(text: &str, exact: &str, edits: &[&str]) -> Vec<AnchorState> {
        assert_eq!(text.matches(exact).count(), 1, "{exact:?} in {text:?}");
        let start = text[..text.find(exact).unwrap()].chars().count();
        let end = start + exact.chars().count();
        let mut anchor = crate::anchor::build_anchor(text, "rev0", start, end);
        let mut states = Vec::new();
        for edited in edits {
            let result = reanchor(&anchor, edited, "rev1");
            states.push(result.state);
            anchor = result.anchor;
        }
        states
    }

    #[test]
    fn a_match_that_may_be_other_text_is_stale() {
        for (text, exact, edited) in [
            ("Cost: $10\n", "10", "Cost: $100\n"),
            ("Cost: $10\n", "10", "Cost: $10.50\n"),
            ("Cost: $10\n", "10", "Cost: $2,10\n"),
            ("Fox\n", "Fox", "The Foxes ran.\n"),
            ("Fox\n", "Fox", "The Fox ran.\n"),
            (
                "Total: 10 units.\n\nCost: 20 dollars.\n",
                "20",
                "Total: 20 units.\n\nCost: 30 dollars.\n",
            ),
            // The same, hard-wrapped.
            (
                "Total:\n10 units.\n\nCost:\n20 dollars.\n",
                "20",
                "Total:\n20 units.\n\nCost:\n30 dollars.\n",
            ),
            // Lines of one quote, and an indented one of a paragraph, are one block.
            (
                "> Total:\n> 10 units.\n\n> Cost:\n> 20 dollars.\n",
                "20",
                "> Total:\n> 20 units.\n\n> Cost:\n> 30 dollars.\n",
            ),
            (
                "Cost\n    is\n20 dollars.\n",
                "20",
                "Total\n    was\n20 units.\n",
            ),
            // Formatting around it changes both sides.
            ("Buy 10 now.\n", "10", "Buy **10** now.\n"),
            // Edited where it was, though the same text is elsewhere too.
            ("- 10\n- 7\n", "10", "- 100\n- 10\n"),
            // Nothing around it is the same, and other places have the text.
            ("A cat sat.\n", "cat", "B cat ran.\n\nMy cat is old.\n"),
        ] {
            let got = states(text, exact, &[edited]);
            assert_eq!(got, [AnchorState::Stale], "{exact:?} in {edited:?}");
        }
    }

    #[test]
    fn a_match_with_something_unchanged_next_to_it_stays_attached() {
        for (text, exact, edits) in [
            // It moved with its block, twice: the context of a re-anchored anchor
            // includes text of the blocks around it.
            (
                "One.\n\nThe cost is 20 dollars.\n\nTwo.\n",
                "20",
                &[
                    "New.\n\nOne.\n\nThe cost is 20 dollars.\n\nTwo.\n",
                    "One.\n\nOther.\n\nThe cost is 20 dollars.\n\nMore.\n",
                ][..],
            ),
            (
                "# A\nText\n```\ncode\n```\nFox ran\n# B\n",
                "Fox ran",
                &["# A\n```\ncode\n```\nFox ran\n# B\n", "# C\nFox ran\n- x\n"],
            ),
            ("- a\n- b\n- c\n", "b", &["- c\n- a\n- b\n", "- b\n- d\n"]),
            // Edited on one side only.
            ("Cost: 20 dollars.\n", "20", &["Price: 20 dollars.\n"]),
            ("Cost: 20 dollars.\n", "20", &["Cost: 20 euros.\n"]),
            ("Cost: 20\n", "20", &["Price: 20\n"]),
            ("- old Fox\n  - sub\n", "Fox", &["- red Fox\n  - sub\n"]),
            // A quote or a paragraph right after another block, or right before.
            ("Before.\n> Fox ran.\n", "Fox", &["Before.\n> Fox slept.\n"]),
            ("The Fox\n> Quote.\n", "Fox", &["A Fox\n> Quote.\n"]),
            ("    code\nFox ran.\n", "Fox", &["    code\nFox walked.\n"]),
            (
                "# A\n    a\n\n    b\nFox ran.\n",
                "Fox",
                &["# A\n    a\n\n    b\nFox sat.\n"],
            ),
            (
                ">     code\n> Fox ran.\n",
                "Fox",
                &[">     code\n> Fox sat.\n"],
            ),
            ("    a Fox\nText.\n", "Fox", &["    b Fox\nText.\n"]),
            // After a list item that is only a heading, or empty.
            ("- # A\n  Fox ran.\n", "Fox", &["- # A\n  Fox sat.\n"]),
            ("1.\n   Fox ran.\n", "Fox", &["1.\n   Fox sat.\n"]),
            // Lines of one quote, whose first marker isn't stored.
            ("> One\n> Fox ran.\n", "Fox", &["> One\n> Fox sat.\n"]),
            ("> The Fox\n> ran.\n", "Fox", &["> A Fox\n> ran.\n"]),
            // An indented line that continues its paragraph.
            (
                "One\n    two\nFox ran.\n",
                "Fox",
                &["One\n    two\nFox sat.\n"],
            ),
            // Wrapped at other places.
            (
                "The cost is\n20 dollars now.\n",
                "20",
                &["The\ncost is 20\ndollars now.\n"],
            ),
            // Only the blocks next to it changed, without a blank line between.
            ("text\n# Fox\nmore\n", "# Fox", &["other\n# Fox\nlines\n"]),
            // Part of a word or number before, too.
            ("The foxes ran.\n", "fox", &["Two foxes ran.\n"]),
            // A word that only contains it is nearer.
            (
                "Fox\n\nEnd.\n",
                "Fox",
                &["A\n\nFoxes ran.\n\nFox\n\nEnd.\n"],
            ),
            // So is one at its old place.
            (
                "Fox ran.\n\nEnd.\n",
                "Fox",
                &["Foxes hid.\n\nFox ran.\n\nEnd.\n"],
            ),
            // Any character can begin a word in these.
            (
                "\u{732B}\n",
                "\u{732B}",
                &["\u{732B}\u{304C}\u{597D}\u{304D}\n"],
            ),
            (
                "\u{ACE0}\u{C591}\n",
                "\u{ACE0}\u{C591}",
                &["\u{ACE0}\u{C591}\u{C774}\n"],
            ),
            (
                "\u{0E41}\u{0E21}\u{0E27}\n",
                "\u{0E41}\u{0E21}\u{0E27}",
                &["\u{0E41}\u{0E21}\u{0E27}\u{0E01}\u{0E34}\u{0E19}\n"],
            ),
            ("10\n", "10", &["10\u{5186}\n"]),
        ] {
            let got = states(text, exact, edits);
            let attached = vec![AnchorState::Attached; edits.len()];
            assert_eq!(got, attached, "{exact:?} in {text:?}");
        }
    }

    /// Limits that the rationale of Section 14.7 names: a sign, unit or group of
    /// digits next to a number isn't part of it, and the other side still fits.
    #[test]
    fn a_sign_unit_or_digit_group_does_not_make_a_match_stale() {
        for (text, edited) in [
            ("Delta: 10\n", "Delta: -10\n"),
            ("Delta: 10\n", "Delta: 10%\n"),
            ("Delta: 10 units\n", "Delta: 10 000 units\n"),
        ] {
            assert_eq!(states(text, "10", &[edited]), [AnchorState::Attached]);
        }
    }

    /// Every line of a real document, and words in it, as whole or partial anchors:
    /// moving it doesn't change any of their states.
    #[test]
    fn moved_text_stays_attached() {
        let text: String = SPEC.split_inclusive('\n').take(160).collect();
        let twice = format!("New.\n\n{text}");
        let thrice = format!("# Other\n\nMore text.\n\n{twice}\nThe end.\n");
        let mut checked = 0;
        let mut at = 0;
        for line in text.split_inclusive('\n') {
            let len = line.trim_end().chars().count();
            let last = line
                .trim_end()
                .chars()
                .rev()
                .take_while(|c| *c != ' ')
                .count();
            for (start, end) in [(0, len), (len - last, len), (len / 3, len / 2)] {
                if start == end {
                    continue;
                }
                let anchor = crate::anchor::build_anchor(&text, "a", at + start, at + end);
                // Repeated text can be too close to call for other reasons.
                if text.matches(&anchor.exact).count() > 1 {
                    continue;
                }
                let once = reanchor(&anchor, &text, "b");
                assert_eq!(once.state, AnchorState::Attached, "{anchor:?}");
                let moved = reanchor(&once.anchor, &twice, "c");
                assert_eq!(moved.state, AnchorState::Attached, "{anchor:?}");
                let moved = reanchor(&moved.anchor, &thrice, "d");
                assert_eq!(moved.state, AnchorState::Attached, "{anchor:?}");
                checked += 1;
            }
            at += line.chars().count();
        }
        assert!(checked > 100, "{checked}");
    }

    /// Commits each of `texts` in turn, and returns the state of `record` after each.
    fn commit_all(record: &mut serde_json::Value, texts: &[&str]) -> Vec<String> {
        let mut states = Vec::new();
        for text in texts {
            let records = std::slice::from_ref(record);
            if let Some((new, _)) = reanchor_all_comments(records, text, "later").pop() {
                *record = new;
                // Each text is a new revision.
                if record["anchor"]["rev"] == "later" {
                    record["anchor"]["rev"] = "now".into();
                }
            }
            let state = record["anchor_state"].as_str().unwrap_or("attached");
            states.push(state.to_string());
        }
        states
    }

    /// A comment and a suggestion on the first `exact` in `text`.
    fn made_on(text: &str, exact: &str) -> [serde_json::Value; 2] {
        let start = text[..text.find(exact).unwrap()].chars().count();
        let end = start + exact.chars().count();
        let anchor = crate::anchor::build_anchor(text, "made", start, end);
        [
            active_comment(exact, start),
            pending_suggestion(exact, start),
        ]
        .map(|mut record| {
            record["anchor"] = serde_json::to_value(&anchor).unwrap();
            record
        })
    }

    /// Nothing near the match changes after the commit that made it stale. If its context
    /// were stored then, the next commit would attach it there.
    #[test]
    fn what_is_stale_stays_so_until_its_text_is_back() {
        for made in made_on("Cost: $10\n", "10") {
            let mut record = made.clone();
            let texts = [
                "Cost: $100\n",
                "Cost: $100\n\nMore.\n",
                "New.\n\nCost: $100\n\nMore.\n",
            ];
            assert_eq!(commit_all(&mut record, &texts), ["stale"; 3]);
            assert_eq!(record["anchor"], made["anchor"]);
            let restored = "New.\n\nCost: $10\n";
            assert_eq!(commit_all(&mut record, &[restored]), ["attached"]);
            assert_eq!(record["anchor"]["start"], 13);
            assert_eq!(record["last_modified"], made["last_modified"]);
        }
    }

    /// Each side of the text changes in a commit of its own. Together, that would leave
    /// nothing of the context the comment was made with.
    #[test]
    fn edits_on_both_sides_in_two_commits_leave_a_comment_attached() {
        let texts = [
            "The cost was 20 dollars now.\n",
            "The cost was 20 euros now.\n",
            "The cost was 20 euros then.\n",
            "A price was 20 euros then.\n",
        ];
        for made in made_on("The cost is 20 dollars now.\n", "20") {
            let mut record = made.clone();
            assert_eq!(commit_all(&mut record, &texts), ["attached"; 4]);
            assert_eq!(record["last_modified"], made["last_modified"]);
            // In one commit, it may be other text.
            assert_eq!(commit_all(&mut made.clone(), &[texts[1]]), ["stale"]);
        }
    }

    /// After such edits, the text is deleted, and there is other text like it.
    #[test]
    fn text_deleted_after_several_commits_is_not_found_elsewhere() {
        let with_other = |text: &str| format!("{text}\n\nThe other one costs 20 pounds.\n");
        let texts = [
            "The cost was 20 dollars now.",
            "The cost was 20 euros now.",
            "The cost was high.",
            "The cost was too high.",
            "New.\n\nThe cost was too high.",
        ]
        .map(with_other);
        let texts = texts.each_ref().map(|text| &text[..]);
        for mut record in made_on(&with_other("The cost is 20 dollars now."), "20") {
            let states = commit_all(&mut record, &texts);
            assert_eq!(states, ["attached", "attached", "stale", "stale", "stale"]);
            // The anchor is that of the last text that had it.
            let suffix = record["anchor"]["suffix"].as_str().unwrap();
            assert!(suffix.starts_with(" euros now."), "{suffix:?}");
        }
    }
}
