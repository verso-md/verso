//! Finds the text of an anchor in Markdown tables by what is around it (spec
//! Section 14.8).
//!
//! In a table, many cells can have the same text, and a `|` is next to each of them. So
//! the context of a match is compared in four parts: the rows above, the cells before and
//! after it in its row, and the rows below. They are compared in a normal form, without
//! the padding of cells. Tables are found line by line, like the blocks of Section 14.7.

use crate::edit::occurrences;
use crate::reanchor::{block_start, is_blank, is_closed, line_end, quote_markers};
use std::iter::from_fn;
use std::ops::Range;

/// How many USVs of context an anchor has on each side at most (Section 13.2). If it has
/// that many, there can have been more.
const MAX_CONTEXT: usize = 64;

/// A cell of the delimiter row in the normal form. It is the same as every cell of dashes
/// that is stored, as only the width of its column says how many it has. No other text has
/// this character: there, U+0020 is the only whitespace within a line.
const DELIMITERS: char = '\t';

/// The tables of a text, in normal form.
pub(crate) struct Tables {
    /// Each row is followed by a line break, and each table by another.
    text: String,
    chars: Vec<char>,
    /// Where in the source each of `chars` is from.
    source: Vec<Range<usize>>,
    /// For each place in `chars`, where the text without dashes and whitespace at its ends
    /// begins if it is cut there, and where it ends.
    kept: Vec<(usize, usize)>,
    rows: Vec<Row>,
}

struct Row {
    /// Its line in the source, without the line break.
    line: Range<usize>,
    /// Its place in the normal form, without the line break.
    at: Range<usize>,
    /// The place of its table there, without the last line break.
    table: Range<usize>,
}

impl Tables {
    pub(crate) fn new(text: &[char]) -> Self {
        let lines = lines(text);
        let mut tables = Tables {
            text: String::new(),
            chars: Vec::new(),
            source: Vec::new(),
            kept: Vec::new(),
            rows: Vec::new(),
        };
        let mut begin = 0;
        while begin + 1 < lines.len() {
            let delimiters = &text[lines[begin + 1].clone()];
            if !is_table(&text[lines[begin].clone()], delimiters, true) {
                begin += 1;
                continue;
            }
            let depth = quote_depth(delimiters);
            let is_row = |line: &&Range<usize>| goes_on(&text[(*line).clone()], depth);
            let end = begin + 2 + lines[begin + 2..].iter().take_while(is_row).count();
            tables.push(text, &lines[begin..end]);
            begin = end;
        }
        tables.text = tables.chars.iter().collect();
        tables.kept = kept(&tables.chars);
        tables
    }

    fn push(&mut self, text: &[char], lines: &[Range<usize>]) {
        let first_row = self.rows.len();
        let start = self.chars.len();
        for (i, line) in lines.iter().enumerate() {
            let row_start = self.chars.len();
            let content = line.start + markers(&text[line.clone()])..line.end;
            normalize(text, content, i == 1, |c, source| {
                self.chars.push(c);
                self.source.push(source);
            });
            self.rows.push(Row {
                at: row_start..self.chars.len(),
                table: start..start,
                line: line.clone(),
            });
            self.chars.push('\n');
            self.source.push(line.end..line.end);
        }
        let end = self.chars.len() - 1;
        for row in &mut self.rows[first_row..] {
            row.table.end = end;
        }
        self.chars.push('\n');
        self.source.push(self.source[end].clone());
    }

    /// Where the span `at` of the source `text` is in the normal form, without
    /// whitespace and markers at its ends. `None` if it isn't in one table.
    pub(crate) fn locate(&self, text: &[char], at: Range<usize>) -> Option<Range<usize>> {
        let at = trim_span(text, at);
        let row = |at: usize| {
            let after = self.rows.partition_point(|row| row.line.start <= at);
            self.rows[..after].last().filter(|row| at <= row.line.end)
        };
        let (first, last) = (row(at.start)?, row(at.end)?);
        if first.table != last.table {
            return None;
        }
        let sources = |row: &Row| &self.source[row.at.clone()];
        let start = first.at.start + sources(first).partition_point(|s| s.end <= at.start);
        let mut end = last.at.start + sources(last).partition_point(|s| s.start < at.end);
        // It may end in the markers of a row, so with the one before that.
        if end == last.at.start && end > start {
            end -= 1;
        }
        (start < end).then_some(start..end)
    }

    /// How the text around `at`, a place in the normal form, compares with what the
    /// anchored text had around it.
    pub(crate) fn compare(&self, stored: &TableContext, at: &Range<usize>) -> Changes {
        let row = |at: usize| self.rows.partition_point(|row| row.at.start <= at) - 1;
        let (index, last) = (row(at.start), &self.rows[row(at.end)]);
        let first = &self.rows[index];
        // The rest of a cell of dashes says nothing. These are looked up, as there can be
        // many matches in a long cell.
        let before = first.at.start..self.kept[at.start].1.max(first.at.start);
        let after = self.kept[at.end].0.min(last.at.end)..last.at.end;
        let rows_above = first.table.start..first.at.start.max(first.table.start + 1) - 1;
        let rows_below = (last.at.end + 1).min(last.table.end)..last.table.end;

        let before = stored.before.compare(&self.chars[before]);
        let after = stored.after.compare(&self.chars[after]);
        let above = stored.above.compare(&self.chars[rows_above], before);
        let below = stored.below.compare(&self.chars[rows_below], after);

        let parts = [above, before, after, below];
        let count = |wanted: Part| parts.iter().filter(|&&part| part == wanted).count();
        let changed = count(Part::Changed);
        // The anchored text says itself which row it is, if it is all the text of one.
        let is_whole_row = stored.is_whole_row && before != Part::Changed && after != Part::Changed;
        // Many tables have the same header, so if there are no other rows, that and the end
        // of the table aren't much.
        let is_row = |n: usize| index >= n && self.rows[index - n].at.start == first.table.start;
        let is_only_row = is_row(2) && last.at.end == last.table.end;
        let is_only_header = is_only_row && above == Part::Fits && below == Part::Fits;
        let fitting = count(Part::Fits) + usize::from(is_whole_row) - usize::from(is_only_header);
        // A table has only one header row, and a new column changes all rows below it.
        let is_header = matches!(stored.above, Rows::None) && above == Part::Fits;
        let excused = usize::from(is_header && below == Part::Changed);
        // Dashes from another row can be the same as the delimiter row, but not the header
        // row above them.
        let is_in_delimiter_row = is_row(1) && above != Part::Fits;
        Changes {
            changed,
            before: above != Part::Changed && before != Part::Changed,
            after: after != Part::Changed && below != Part::Changed,
            is_doubtful: fitting <= changed - excused || is_in_delimiter_row,
        }
    }

    /// Where the anchored text is in a table of the source `text`: of the matches that
    /// aren't doubtful, the one around which the least changed, then the closest to
    /// `start`. `is_in_new_word` is whether a span is doubtful for that reason. Also
    /// returns whether it may as well be another one.
    pub(crate) fn find(
        &self,
        stored: &TableContext,
        start: usize,
        text: &[char],
        is_in_new_word: impl Fn(usize, usize) -> bool,
    ) -> Option<(Range<usize>, bool)> {
        let (leading, trailing) = (&stored.leading[..], &stored.trailing[..]);
        let mut matches: Vec<_> = (stored.exact.iter())
            .flat_map(|exact| {
                let len = exact.chars().count();
                occurrences(&self.text, exact).map(move |(_, at)| at..at + len)
            })
            .filter_map(|at| {
                let changes = self.compare(stored, &at);
                if changes.is_doubtful {
                    return None;
                }
                let from = self.source[at.start].start;
                let to = self.source[at.end - 1].end;
                let (before, after) = (&text[..from], &text[to..]);
                // The padding that was anchored too, as it is now.
                let is_padding = |c: &&char| c.is_whitespace() && **c != '\n';
                let from = from
                    - if leading.is_empty() || before.ends_with(leading) {
                        leading.len()
                    } else {
                        before.iter().rev().take_while(is_padding).count()
                    };
                let to = to
                    + if trailing.is_empty() || after.starts_with(trailing) {
                        trailing.len()
                    } else {
                        after.iter().take_while(is_padding).count()
                    };
                (!is_in_new_word(from, to)).then_some((
                    changes.changed,
                    start.abs_diff(from),
                    from,
                    to,
                ))
            })
            .collect();
        matches.sort_unstable();
        let &(changed, _, from, to) = matches.first()?;
        // If all that is stored is in its row, the rows next to it can't tell it from
        // others, and the distance doesn't either: the row is longer than what is stored.
        let is_all_in_row = stored.before.is_cut && stored.after.is_cut;
        let is_tie = matches.get(1).is_some_and(|other| other.0 == changed);
        Some((from..to, is_all_in_row && is_tie))
    }
}

/// How a match in a table compares with what the anchored text had around it.
pub(crate) struct Changes {
    /// How many of the four parts have changed.
    changed: usize,
    /// Whether nothing before it has changed.
    pub(crate) before: bool,
    /// Whether nothing after it has.
    pub(crate) after: bool,
    /// No more parts fit than have changed, so it may be in another cell.
    pub(crate) is_doubtful: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Fits,
    Changed,
    /// It says nothing about the match: there is only table syntax, or it isn't stored.
    Neither,
}

/// What an anchor's stored context says about its place in a table.
pub(crate) struct TableContext {
    above: Rows,
    before: Cells,
    after: Cells,
    below: Rows,
    /// The anchored text is all the text of its row, or rows.
    is_whole_row: bool,
    /// One of the stored rows has only dashes. If not, it may be other text with a `|`.
    pub(crate) has_row_of_dashes: bool,
    /// The normal form of the anchored text, also with a row of dashes in it as the
    /// delimiter row.
    exact: Vec<String>,
    /// What it had at its ends besides that: whitespace and markers.
    leading: Vec<char>,
    trailing: Vec<char>,
}

/// A part of the stored context, in normal form.
struct Stored {
    text: Vec<char>,
    is_before: bool,
    /// The word at the end that is farther from the anchored text is whole.
    ends_with_word: bool,
}

impl Stored {
    /// `is_cut` is whether more can have followed at the end that is farther from the
    /// anchored text, and `is_in_cell` whether the other one can be within a cell.
    fn new(
        old: &[char],
        at: Range<usize>,
        is_before: bool,
        is_cut: bool,
        is_in_cell: bool,
    ) -> Self {
        let part = &old[at.clone()];
        let (last, beyond) = if is_before {
            (part.first(), old[..at.start].last())
        } else {
            // The last line may have been cut in its markers, which don't count.
            let line_break = part.iter().rposition(|&c| c == '\n');
            let end = line_break.filter(|&at| is_blank(&part[at..]));
            let end = trim_span(part, 0..end.unwrap_or(part.len())).end;
            (part[..end].last(), part.get(end))
        };
        // Next to a border or in dashes, whitespace says nothing.
        let is_in_word = last.is_some_and(|c| !matches!(c, '|' | '-' | ':'));
        let mut text = Vec::with_capacity(part.len());
        normalize(old, at, false, |c, _| text.push(c));
        // A part of a cell of dashes can't be told from other text.
        let is_cut_in_cell = if is_before {
            (is_cut, is_in_cell)
        } else {
            (is_in_cell, is_cut)
        };
        Stored {
            text: trim_dashes(&text, is_cut_in_cell).to_vec(),
            is_before,
            ends_with_word: is_in_word && (!is_cut || beyond.is_some_and(|c| c.is_whitespace())),
        }
    }

    /// Whether `new`, what is on that side of a match, is the same, or goes on after this
    /// if `is_cut`.
    fn fits(&self, new: &[char], is_cut: bool) -> bool {
        let next = if self.is_before {
            beyond_same(self.text.iter().rev(), new.iter().rev())
        } else {
            beyond_same(self.text.iter(), new.iter())
        };
        next.is_some_and(|next| match next {
            None => true,
            Some(c) => is_cut && (!self.ends_with_word || matches!(c, ' ' | '|' | '\n')),
        })
    }
}

/// `None` if `new` doesn't begin with `stored`, and otherwise the character after that.
fn beyond_same<'a>(
    stored: impl Iterator<Item = &'a char>,
    mut new: impl Iterator<Item = &'a char>,
) -> Option<Option<&'a char>> {
    let mut stored = stored.peekable();
    while stored.peek().is_some() {
        let c = new.next()?;
        if *c == DELIMITERS {
            let cell: Vec<char> = from_fn(|| stored.next_if(|c| matches!(c, '-' | ':')))
                .copied()
                .collect();
            if !is_dashes(&cell) {
                return None;
            }
        } else if stored.next() != Some(c) {
            return None;
        }
    }
    Some(new.next())
}

/// The stored cells on one side of the anchored text.
struct Cells {
    stored: Stored,
    /// The row goes on beyond what is stored.
    is_cut: bool,
}

impl Cells {
    fn new(old: &[char], at: Range<usize>, is_before: bool, is_cut: bool) -> Self {
        Cells {
            stored: Stored::new(old, at, is_before, is_cut, true),
            is_cut,
        }
    }

    fn has_text(&self) -> bool {
        self.stored.text.iter().any(|&c| is_evidence(c))
    }

    fn compare(&self, new: &[char]) -> Part {
        match self.stored.fits(new, self.is_cut) {
            false => Part::Changed,
            true if self.has_text() => Part::Fits,
            true => Part::Neither,
        }
    }
}

/// The stored rows on one side of the anchored text's.
enum Rows {
    /// There are none: its row is the first or the last one of the table.
    None,
    /// Nothing that is stored says what they are.
    Unknown,
    Stored(Stored),
}

impl Rows {
    /// `at` is `None` if there is no line break on this side.
    fn new(old: &[char], at: Option<Range<usize>>, is_before: bool, is_cut: bool) -> Self {
        let stored = at.map(|at| Stored::new(old, at, is_before, is_cut, false));
        // A `|` alone may be all that is stored of a row.
        let is_nothing = |c: &char| is_cut && matches!(c, '|' | '\n');
        match stored.filter(|stored| !stored.text.iter().all(is_nothing)) {
            Some(stored) => Rows::Stored(stored),
            None if is_cut => Rows::Unknown,
            None => Rows::None,
        }
    }

    /// `cells` is the result for the cells on this side.
    fn compare(&self, new: &[char], cells: Part) -> Part {
        let fits = match self {
            Rows::None => new.is_empty(),
            // A row that is new at the other end of the table doesn't matter.
            Rows::Stored(stored) => stored.fits(new, true),
            // All that is stored is in the row. If that fits, it is as good as more rows.
            Rows::Unknown if cells == Part::Fits => true,
            Rows::Unknown => return Part::Neither,
        };
        if fits {
            Part::Fits
        } else {
            Part::Changed
        }
    }
}

impl TableContext {
    /// `old` is an anchor's prefix, its text at `at`, and its suffix. `None` if the
    /// anchored text isn't from one table.
    pub(crate) fn new(old: &[char], at: Range<usize>) -> Option<Self> {
        if !has_border(old) {
            return None;
        }
        let is_cut = (at.start >= MAX_CONTEXT, old.len() - at.end >= MAX_CONTEXT);
        let anchored = at.clone();
        let at = trim_span(old, at);
        if at.is_empty() {
            return None;
        }
        let StoredRows { lines, is_cut } = StoredRows::find(old, &at, is_cut)?;

        let begin = |row: usize| {
            let line = &old[lines[row].clone()];
            lines[row].start
                + if row > 0 || is_cut.0 {
                    quote_markers(line)
                } else {
                    markers(line)
                }
        };
        // The markers of its first and last line are no part of the table.
        let row_of = |at: usize| lines.partition_point(|line| line.start <= at) - 1;
        let (first, mut last) = (row_of(at.start), row_of(at.end));
        let mut end = at.end;
        while first < last && end <= begin(last) {
            last -= 1;
            end = lines[last].end;
        }
        let start = begin(first).max(at.start);
        if start >= end {
            return None;
        }
        let at = trim_span(old, start..end);
        let is_first = first == 0;
        let is_last = last + 1 == lines.len();
        let end = lines[lines.len() - 1].end;

        let before = begin(first)..at.start;
        let before = Cells::new(old, before, true, is_cut.0 && is_first);
        let above = (!is_first).then(|| begin(0)..lines[first - 1].end);
        let above = Rows::new(old, above, true, is_cut.0);
        let after = at.end..lines[last].end;
        let after = Cells::new(old, after, false, is_cut.1 && is_last);
        let below = (!is_last).then(|| begin(last + 1)..end);
        let below = Rows::new(old, below, false, is_cut.1);

        let is_whole_row = [&before, &after]
            .iter()
            .all(|cells| !cells.is_cut && !cells.has_text());
        // Whether its first and last cell are whole. More whitespace than is stored can only
        // be padding.
        let row_start = trim_span(old, begin(first)..at.start);
        let row_end = trim_span(old, at.end..lines[last].end);
        let is_whole = (
            row_start.is_empty() || is_border(old, row_start.end - 1) || is_border(old, at.start),
            row_end.is_empty() || is_border(old, row_end.start) || is_border(old, at.end - 1),
        );
        let mut exact = Vec::new();
        normalize(old, at.clone(), false, |c, _| exact.push(c));
        let has_row_of_dashes = (0..lines.len()).any(|row| {
            let row = &old[begin(row)..lines[row].end];
            has_border(row) && is_row_of_dashes(row)
        });
        Some(TableContext {
            above,
            before,
            after,
            below,
            is_whole_row,
            has_row_of_dashes,
            exact: with_delimiter_row(&exact, is_whole),
            leading: old[anchored.start..at.start].to_vec(),
            trailing: old[at.end..anchored.end].to_vec(),
        })
    }
}

/// `exact`, anchored text in normal form, and the same with a row of dashes as the delimiter
/// row. As that is the second row of a table, it can only be one of the first two lines.
/// `is_whole` is whether the first and the last cell are whole.
fn with_delimiter_row(exact: &[char], is_whole: (bool, bool)) -> Vec<String> {
    let lines = lines(exact);
    let mut all = vec![exact.iter().collect()];
    for (i, line) in lines.iter().enumerate().take(2) {
        let is_cut = (i == 0 && !is_whole.0) || (i + 1 == lines.len() && !is_whole.1);
        if is_cut || !is_row_of_dashes(&exact[line.clone()]) {
            continue;
        }
        let mut row = Vec::new();
        normalize(exact, line.clone(), true, |c, _| row.push(c));
        let (before, after) = (&exact[..line.start], &exact[line.end..]);
        all.push(before.iter().chain(&row).chain(after).collect());
    }
    all
}

/// The table in the old text that the anchored text is from, as far as it is stored.
struct StoredRows {
    lines: Vec<Range<usize>>,
    /// Whether more rows, or more of its first and last row, can have been there before
    /// and after what is stored.
    is_cut: (bool, bool),
}

impl StoredRows {
    /// `is_cut` is whether more text can have been before and after `old`. Then the first
    /// line may be a row of a table that begins before it, and the last one may be the
    /// beginning of another one.
    fn find(old: &[char], at: &Range<usize>, is_cut: (bool, bool)) -> Option<Self> {
        let lines = lines(old);
        let line = |i: usize| &old[lines[i].clone()];
        let is_header = |i: usize| match lines.get(i + 1) {
            Some(next) if is_table(line(i), &old[next.clone()], i > 0) => true,
            _ if !is_cut.1 || i + 2 < lines.len() => false,
            // The delimiter row may only be stored in part.
            next => {
                let next = next.map_or(&[][..], |next| &old[next.clone()]);
                let is_syntax = |c: &char| matches!(c, '|' | '-' | ':' | '>') || c.is_whitespace();
                has_border(line(i)) && !is_closed(line(i)) && next.iter().all(is_syntax)
            }
        };
        let is_row = |i: usize, depth: usize| {
            (is_cut.1 && i + 1 == lines.len() && is_blank(line(i))) || goes_on(line(i), depth)
        };
        let mut begin = 0;
        while begin < lines.len() && lines[begin].start <= at.start {
            let is_start_cut = is_cut.0 && begin == 0;
            if !is_start_cut && !is_header(begin) {
                begin += 1;
                continue;
            }
            // The first line of a table that is cut may lack its markers.
            let depth = lines
                .get(begin + 1)
                .map_or(0, |_| quote_depth(line(begin + 1)));
            let mut end = (begin + if is_start_cut { 1 } else { 2 }).min(lines.len());
            while end < lines.len() && is_row(end, depth) {
                // Text can be directly above a table. A row above a header has a border.
                if is_start_cut && !has_border(line(end - 1)) && is_header(end) {
                    break;
                }
                end += 1;
            }
            if at.end <= lines[end - 1].end {
                let is_cut = (is_start_cut, is_cut.1 && end == lines.len());
                let lines = lines[begin..end].to_vec();
                let has_border = lines.iter().any(|line| has_border(&old[line.clone()]));
                return has_border.then_some(StoredRows { lines, is_cut });
            }
            begin = end;
        }
        None
    }
}

/// The lines of `text`, without their line breaks.
fn lines(text: &[char]) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    let mut begin = 0;
    loop {
        let end = line_end(text, begin);
        lines.push(begin..end);
        if end == text.len() {
            return lines;
        }
        begin = end + 1;
    }
}

/// Whether `line` is one more row of a table whose rows have `depth` quote markers.
fn goes_on(line: &[char], depth: usize) -> bool {
    !is_closed(line) && block_start(line).is_none() && quote_depth(line) == depth
}

/// Whether `header` and `delimiters`, two lines in a row, are the header row and the
/// delimiter row of a table. If not `is_whole`, the first one may lack its `>`: a stored
/// prefix begins after them.
fn is_table(header: &[char], delimiters: &[char], is_whole: bool) -> bool {
    let row = &delimiters[quote_markers(delimiters)..];
    // Most lines end here.
    if !matches!(row.first(), Some('|' | '-' | ':')) || !row.contains(&'|') {
        return false;
    }
    let cells = cells(row);
    let (depth, next_depth) = (quote_depth(header), quote_depth(delimiters));
    cells.iter().all(|cell| is_dashes(cell))
        && block_start(delimiters).is_none()
        && !is_closed(header)
        && (depth == next_depth || (!is_whole && depth < next_depth))
        && self::cells(&header[markers(header)..]).len() == cells.len()
}

/// The cells of `row`, a line without its markers.
fn cells(row: &[char]) -> Vec<&[char]> {
    let row = trim(row);
    let start = usize::from(row.first() == Some(&'|'));
    let borders = (start..row.len()).filter(|&at| is_border(row, at));
    let mut cells = Vec::new();
    let mut begin = start;
    for border in borders {
        cells.push(trim(&row[begin..border]));
        begin = border + 1;
    }
    if begin < row.len() || cells.is_empty() {
        cells.push(trim(&row[begin..]));
    }
    cells
}

/// Whether the character at `at` is a `|` between two cells, and not an escaped one.
fn is_border(text: &[char], at: usize) -> bool {
    text[at] == '|' && (at == 0 || text[at - 1] != '\\')
}

fn has_border(text: &[char]) -> bool {
    (0..text.len()).any(|at| is_border(text, at))
}

/// Whether `row`, a line without its markers, has nothing but cells of dashes.
fn is_row_of_dashes(row: &[char]) -> bool {
    cells(row).iter().all(|cell| is_dashes(cell))
}

/// Whether `cell` can be in a delimiter row.
fn is_dashes(cell: &[char]) -> bool {
    cell.contains(&'-') && cell.iter().all(|c| matches!(c, '-' | ':'))
}

/// How many characters of `line` are markers of the blocks that it is in or starts.
fn markers(line: &[char]) -> usize {
    block_start(line).unwrap_or_else(|| quote_markers(line))
}

/// How many `>` the markers of `line` have.
fn quote_depth(line: &[char]) -> usize {
    line[..markers(line)].iter().filter(|&&c| c == '>').count()
}

/// Call `push` for each character of the normal form of `text[part]`, with the range of
/// `text` that it stands for. `is_delimiters` is whether `part` is a delimiter row.
fn normalize(
    text: &[char],
    part: Range<usize>,
    is_delimiters: bool,
    mut push: impl FnMut(char, Range<usize>),
) {
    let mut begin = part.start;
    loop {
        let end = begin + line_end(&text[begin..part.end], 0);
        if begin > part.start {
            begin += quote_markers(&text[begin..end]);
        }
        let mut cell = begin;
        while let Some(border) = (cell..end).find(|&at| is_border(text, at)) {
            normalize_cell(text, cell..border, is_delimiters, &mut push);
            push('|', border..border + 1);
            cell = border + 1;
        }
        normalize_cell(text, cell..end, is_delimiters, &mut push);
        if end == part.end {
            return;
        }
        push('\n', end..end + 1);
        begin = end + 1;
    }
}

fn normalize_cell(
    text: &[char],
    cell: Range<usize>,
    is_delimiters: bool,
    push: &mut impl FnMut(char, Range<usize>),
) {
    let cell = trim_span(text, cell);
    if is_delimiters && !cell.is_empty() {
        push(DELIMITERS, cell);
        return;
    }
    let mut at = cell.start;
    while at < cell.end {
        let rest = &text[at..cell.end];
        let spaces = rest.iter().take_while(|c| c.is_whitespace()).count();
        if spaces > 0 {
            push(' ', at..at + spaces);
        } else {
            push(text[at], at..at + 1);
        }
        at += spaces.max(1);
    }
}

/// Whether `c` says something about a place in a table, and isn't only its syntax.
pub(crate) fn is_evidence(c: char) -> bool {
    c != '|' && !is_dash_or_space(c)
}

fn is_dash_or_space(c: char) -> bool {
    matches!(c, '-' | ':') || c.is_whitespace()
}

/// `text` without whitespace at its ends, and without `-` and `:` at the start and the end
/// if that `is_cut`.
fn trim_dashes(text: &[char], is_cut: (bool, bool)) -> &[char] {
    let is_trimmed = |c: char, is_cut: bool| c.is_whitespace() || (is_cut && is_dash_or_space(c));
    let Some(start) = text.iter().position(|&c| !is_trimmed(c, is_cut.0)) else {
        return &[];
    };
    let end = text.iter().rposition(|&c| !is_trimmed(c, is_cut.1));
    &text[start..end.map_or(start, |end| end + 1)]
}

/// For each place in `text` and its end, where the first character that isn't a dash or
/// whitespace is from there on, and where the last one before there ends.
fn kept(text: &[char]) -> Vec<(usize, usize)> {
    let mut kept = vec![(text.len(), 0); text.len() + 1];
    for (at, &c) in text.iter().enumerate() {
        kept[at + 1].1 = if is_dash_or_space(c) {
            kept[at].1
        } else {
            at + 1
        };
    }
    for (at, &c) in text.iter().enumerate().rev() {
        kept[at].0 = if is_dash_or_space(c) {
            kept[at + 1].0
        } else {
            at
        };
    }
    kept
}

fn trim(text: &[char]) -> &[char] {
    &text[trim_span(text, 0..text.len())]
}

/// The span `at` of `text` without whitespace at its ends. It is empty if there is
/// nothing else.
fn trim_span(text: &[char], at: Range<usize>) -> Range<usize> {
    let spaces = |c: &&char| c.is_whitespace();
    let start = at.start + text[at.clone()].iter().take_while(spaces).count();
    let end = at.end - text[start..at.end].iter().rev().take_while(spaces).count();
    start..end
}

#[cfg(test)]
mod tests {
    use super::*;
    use pulldown_cmark::{Event, Options, Parser, Tag};

    /// The lines of each table, as [`Tables`] finds them.
    fn found(text: &str) -> Vec<Vec<String>> {
        let chars: Vec<char> = text.chars().collect();
        let tables = Tables::new(&chars);
        let mut found: Vec<Vec<String>> = Vec::new();
        let mut table = usize::MAX;
        for row in &tables.rows {
            if row.table.start != table {
                table = row.table.start;
                found.push(Vec::new());
            }
            let line = chars[row.line.clone()].iter().collect();
            found.last_mut().unwrap().push(line);
        }
        found
    }

    /// The lines of each table, as the Markdown parser finds them.
    fn parsed(text: &str) -> Vec<Vec<String>> {
        let options = Options::ENABLE_TABLES | Options::ENABLE_GFM | Options::ENABLE_TASKLISTS;
        Parser::new_ext(text, options)
            .into_offset_iter()
            .filter(|(event, _)| matches!(event, Event::Start(Tag::Table(_))))
            .map(|(_, at)| {
                let start = text[..at.start].rfind('\n').map_or(0, |i| i + 1);
                let lines = text[start..at.end].trim_end().lines();
                lines.map(String::from).collect()
            })
            .collect()
    }

    #[test]
    fn tables_are_where_the_parser_finds_them() {
        for text in [
            include_str!("../../../spec/verso-spec.md"),
            include_str!("../../../spec/verso-protocol.md"),
            include_str!("../../../spec/verso-cli.md"),
        ] {
            let tables = parsed(text);
            assert!(tables.len() > 3);
            assert_eq!(found(text), tables);
        }
        for (text, tables) in [
            ("| a | b |\n| - | - |\n", 1),
            ("a | b\n:-: | -\n", 1),
            ("| a |\n| - |\n| b |\n", 1),
            // Lines without a `|` are rows, up to the end of the block.
            ("| a |\n| - |\nb\n\nc\n", 1),
            ("| a |\n| - |\n# b\n", 1),
            ("| a |\n| - |\n- b\n", 1),
            ("| a |\n| - |\n> b\n", 1),
            ("| a |\n| - |\n\n| a |\n| - |\n", 2),
            ("text\n| a |\n| - |\n", 1),
            ("# text\n| a |\n| - |\n", 1),
            ("> | a |\n> | - |\n> | b |\n| c |\n", 1),
            ("- | a |\n  | - |\n  | b |\n- c\n", 1),
            ("1. x\n\n   | a |\n   | - |\n   | b |\n", 1),
            // An escaped `|` is text, also in code. Another one in code isn't.
            ("| a \\| b |\n| - |\n", 1),
            ("| `a \\| b` |\n| - |\n", 1),
            ("| `a | b` |\n| - | - |\n", 1),
            ("| `a | b` |\n| - |\n", 0),
            ("| a | b |\n| - |\n", 0),
            ("| a |\n| - | - |\n", 0),
            ("| a | b |\n| - | |\n", 0),
            ("| a |\n| = |\n", 0),
            ("| a |\n\n| - |\n", 0),
            ("a\n-\n", 0),
            ("# a | b\n- | -\n", 0),
            ("| - |\n", 0),
            ("> | a |\n| - |\n", 0),
        ] {
            assert_eq!(found(text), parsed(text), "{text:?}");
            assert_eq!(found(text).len(), tables, "{text:?}");
        }
        // By Section 14.7, a list item begins here, though the parser takes it for a table.
        assert!(found("a | b\n- | -\n").is_empty());
    }

    fn readable(normal: &[char]) -> String {
        normal.iter().collect::<String>().replace(DELIMITERS, "-")
    }

    #[test]
    fn the_normal_form_has_no_padding() {
        for (text, expected) in [
            ("| a | b |\n| c  d |", "|a|b|\n|c d|"),
            ("|a|b|\n|c d|", "|a|b|\n|c d|"),
            ("> | a |\n> | b |", ">|a|\n|b|"),
            // An empty cell isn't the end of a row.
            ("| a | | b |", "|a||b|"),
            ("| a |\n| b |", "|a|\n|b|"),
            ("| a \\| b |", "|a \\| b|"),
            // Dashes are text like any other.
            ("| -- | a - |\n| - |", "|--|a -|\n|-|"),
        ] {
            let chars: Vec<char> = text.chars().collect();
            let mut normal = String::new();
            normalize(&chars, 0..chars.len(), false, |c, _| normal.push(c));
            assert_eq!(normal, expected, "{text:?}");
        }
    }

    /// Only in the delimiter row, the number of dashes and the colons don't count.
    #[test]
    fn the_delimiter_row_fits_every_row_of_dashes() {
        let text = |text: &str| -> Vec<char> { text.chars().collect() };
        let tables = Tables::new(&text("| a | b |\n| --- | :-: |\n| -- | c |\n"));
        assert_eq!(tables.text, "|a|b|\n|\t|\t|\n|--|c|\n\n");
        for (stored, new, next) in [
            ("|-|:--:|", "|\t|\t|", Some(None)),
            ("|-|:--", "|\t|\t|", Some(Some('|'))),
            ("|-|", "|\t|\t|", Some(Some('\t'))),
            ("|-|:|", "|\t|\t|", None),
            ("|-|a|", "|\t|\t|", None),
            ("|-|--a|", "|\t|\t|", None),
            ("|-||", "|\t|\t|", None),
            ("|-|-|", "|-|-|", Some(None)),
            ("|-|-|", "|-|--|", None),
            ("|a|", "|a", None),
        ] {
            let found = beyond_same(text(stored).iter(), text(new).iter()).map(|c| c.copied());
            assert_eq!(found, next, "{stored:?} {new:?}");
        }
    }

    #[test]
    fn dashes_are_trimmed_where_a_cell_can_be_cut() {
        let trimmed = |text: &str, is_cut| -> String {
            let chars: Vec<char> = text.chars().collect();
            trim_dashes(&chars, is_cut).iter().collect()
        };
        for text in [" -a:-", ":-", " ", ""] {
            let dashes = |c| matches!(c, '-' | ':' | ' ');
            assert_eq!(trimmed(text, (false, false)), text.trim());
            assert_eq!(trimmed(text, (true, true)), text.trim_matches(dashes));
            assert_eq!(
                trimmed(text, (true, false)),
                text.trim_start_matches(dashes)
            );
            assert_eq!(
                trimmed(text, (false, true)),
                text.trim_end_matches(dashes).trim()
            );
        }
    }

    /// Every cell and every row is found where it is, whatever the widths of the columns.
    #[test]
    fn places_in_the_normal_form_are_the_same_ones_in_the_source() {
        let text = "👋\n\n> | é  é |  b | - |\n> |:--|---|-|\n> | |c\\|d|  👋 |\n\n| x |\n| - |\n";
        let chars: Vec<char> = text.chars().collect();
        let tables = Tables::new(&chars);
        let locate = |part: &str| {
            let from = text[..text.rfind(part).unwrap()].chars().count();
            tables.locate(&chars, from..from + part.chars().count())
        };
        for (part, expected) in [
            ("é  é", "é  é"),
            ("b", "b"),
            (":--", ":--"),
            ("c\\|d", "c\\|d"),
            ("👋 ", "👋"),
            (" x ", "x"),
            // The markers of a line are no part of its row.
            ("-|\n>", "-|"),
            ("> | |c", "| |c"),
        ] {
            let at = locate(part).unwrap_or_else(|| panic!("{part:?} isn't in a table"));
            assert_ne!(tables.chars[at.end - 1], '\n', "{part:?}");
            let source = tables.source[at.start].start..tables.source[at.end - 1].end;
            let source: String = chars[source].iter().collect();
            assert_eq!(source, expected);
        }
        // Not in a table, only in markers, or not in one table.
        for part in ["👋\n", "> ", "👋 |\n\n| x"] {
            assert!(locate(part).is_none(), "{part:?}");
        }
    }

    /// What is stored has the markers of each line, but none of the parts do.
    #[test]
    fn parts_of_the_stored_context_have_no_quote_markers() {
        let old = "| a | b |\n> | - | - |\n> | c | 5 |\n> | d | e |\n";
        let at = old.find('5').unwrap();
        let old: Vec<char> = old.chars().collect();
        let stored = TableContext::new(&old, at..at + 1).unwrap();
        let rows = |rows: &Rows| match rows {
            Rows::Stored(stored) => readable(&stored.text),
            _ => panic!("the rows are stored"),
        };
        assert_eq!(rows(&stored.above), "|a|b|\n|-|-|");
        assert_eq!(readable(&stored.before.stored.text), "|c|");
        assert_eq!(readable(&stored.after.stored.text), "|");
        assert_eq!(rows(&stored.below), "|d|e|");
    }

    /// Only anchored text that is in one table gets the rules for tables.
    #[test]
    fn stored_context_is_from_one_table() {
        let is_from_table = |old: &str| {
            let (before, rest) = old.split_once("[[").unwrap();
            let (exact, after) = rest.split_once("]]").unwrap();
            let old: Vec<char> = format!("{before}{exact}{after}").chars().collect();
            let start = before.chars().count();
            TableContext::new(&old, start..start + exact.chars().count()).is_some()
        };
        let long = "x".repeat(64);
        for (old, expected) in [
            ("| a |\n| - |\n| [[b]] |".to_string(), true),
            ("[[| a |\n| - |\n| b |\n]]".to_string(), true),
            // The first line can lack its `>`, but no other one can.
            ("| a |\n> | - |\n> | [[b]] |".to_string(), true),
            ("> | a |\n| - |\n| [[b]] |".to_string(), false),
            ("| a |\n| - |\n[[| b |\n\n| c |]]\n| - |".to_string(), false),
            ("| a |\n| - |\n[[| b |\n>]] | c |".to_string(), false),
            ("[[Text.\n| a |]]\n| - |".to_string(), false),
            ("Text.\n[[| a |]]\n| - |".to_string(), true),
            ("| a |\n| [[b]] |".to_string(), false),
            ("| a |\n| - |\n| b |\n\n| [[c]] |".to_string(), false),
            // More text can have been before or after it.
            (format!("{long} | a |\n| [[b]] |"), true),
            (format!("{long} |\n\n| [[b]] |"), false),
            (format!("{long}\n[[b]]"), false),
            (format!("{long}\n[[b]]\n\n| c |"), false),
            (format!("| [[a]] | {long} |\n| -"), true),
            (format!("| [[a]] | {long} |\n| -\n"), false),
            (format!("| [[a]] | {long} |\n| - b"), false),
            (format!("[[a]] {long}"), false),
            // What is anchored ends in the markers of the next line.
            ("> | a |\n> | - |\n> [[| b |\n>]] | c |".to_string(), true),
            // Nothing but markers or whitespace is.
            ("> | a |\n> | - |\n[[>]] | b |".to_string(), false),
            ("[[-]] | a |\n  | - |".to_string(), false),
            ("| a |\n| - |\n|[[ ]]|".to_string(), false),
            ("| a |\n| - |\n[[>]]".to_string(), false),
        ] {
            assert_eq!(is_from_table(&old), expected, "{old:?}");
        }
    }
}
