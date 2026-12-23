//! Finds the text of an anchor in Markdown tables by what is around it (spec
//! Section 14.8).
//!
//! In a table, many cells can have the same text, and a `|` is next to each of them. So
//! the context of a match is compared in four parts: the rows above, the cells before and
//! after it in its row, and the rows below. They are compared in a normal form, without
//! the padding of cells. Tables are found line by line, like the blocks of Section 14.7.

use crate::edit::occurrences;
use crate::reanchor::{
    block_start, first_line_end, first_line_markers, is_blank, is_closed, is_last_line, line_begin,
    line_end, quote_markers,
};
use std::ops::Range;

/// How many USVs of context an anchor has on each side at most (Section 13.2). If it has
/// that many, there can have been more.
const MAX_CONTEXT: usize = 64;

/// The tables of a text, in normal form.
pub(crate) struct Tables {
    /// Each row is followed by a line break, and each table by another.
    text: String,
    chars: Vec<char>,
    /// Where in the source each of `chars` is from.
    source: Vec<Range<usize>>,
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
        let mut tables = Tables {
            text: String::new(),
            chars: Vec::new(),
            source: Vec::new(),
            rows: Vec::new(),
        };
        let mut previous: Option<Range<usize>> = None;
        let mut begin = 0;
        while begin < text.len() {
            let line = begin..line_end(text, begin);
            begin = line.end + 1;
            let Some(header) = previous
                .replace(line.clone())
                .filter(|header| is_table(&text[header.clone()], &text[line.clone()], true))
            else {
                continue;
            };
            previous = None;
            let depth = quote_depth(&text[line.clone()]);
            let mut lines = vec![header, line];
            while begin < text.len() {
                let line = begin..line_end(text, begin);
                let row = &text[line.clone()];
                if is_closed(row) || block_start(row).is_some() || quote_depth(row) != depth {
                    break;
                }
                begin = line.end + 1;
                lines.push(line);
            }
            tables.push(text, lines);
        }
        tables.text = tables.chars.iter().collect();
        tables
    }

    fn push(&mut self, text: &[char], lines: Vec<Range<usize>>) {
        let first_row = self.rows.len();
        let start = self.chars.len();
        for line in lines {
            let row_start = self.chars.len();
            let content = line.start + markers(&text[line.clone()])..line.end;
            normalize(text, content, true, |c, source| {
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
    /// whitespace at its ends. `None` if it isn't in one table.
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
        let end = last.at.start + sources(last).partition_point(|s| s.start < at.end);
        Some(start..end.max(start))
    }

    /// How the text around `at`, a place in the normal form, compares with what the
    /// anchored text had around it.
    pub(crate) fn compare(&self, stored: &TableContext, at: &Range<usize>) -> Changes {
        let row = |at: usize| &self.rows[self.rows.partition_point(|row| row.at.start <= at) - 1];
        let (first, last) = (row(at.start), row(at.end));
        let part = |at: Range<usize>| trim_dashes(&self.chars[at]);
        let rows_below = (last.at.end + 1).min(last.table.end)..last.table.end;

        let before = stored
            .before
            .compare(part(first.at.start..at.start), <[char]>::ends_with);
        let after = stored
            .after
            .compare(part(at.end..last.at.end), <[char]>::starts_with);
        let above = stored.above.compare(
            part(first.table.start..first.at.start),
            <[char]>::ends_with,
            before,
        );
        let below = stored
            .below
            .compare(part(rows_below), <[char]>::starts_with, after);

        let parts = [above, before, after, below];
        let count = |wanted: Part| parts.iter().filter(|&&part| part == wanted).count();
        let changed = count(Part::Changed);
        // The anchored text says itself which row it is, if it is all the text of one.
        let is_whole_row = stored.is_whole_row && before != Part::Changed && after != Part::Changed;
        let fitting = count(Part::Fits) + usize::from(is_whole_row);
        // A table has only one header row, and a new column changes all rows below it.
        let is_header = matches!(stored.above, Rows::None) && above == Part::Fits;
        let excused = usize::from(is_header && below == Part::Changed);
        Changes {
            changed,
            before: above != Part::Changed && before != Part::Changed,
            after: after != Part::Changed && below != Part::Changed,
            is_doubtful: fitting <= changed - excused,
        }
    }

    /// Where the anchored text is in a table of the source `text`: of the matches that
    /// aren't doubtful, the one around which the least changed, then the closest to
    /// `start`. `is_in_new_word` is whether a span is doubtful for that reason.
    pub(crate) fn find(
        &self,
        stored: &TableContext,
        start: usize,
        text: &[char],
        is_in_new_word: impl Fn(usize, usize) -> bool,
    ) -> Option<Range<usize>> {
        let (leading, trailing) = (&stored.leading[..], &stored.trailing[..]);
        let len = stored.exact.chars().count();
        occurrences(&self.text, &stored.exact)
            .filter_map(|(_, at)| {
                let at = at..at + len;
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
            .min()
            .map(|(_, _, from, to)| from..to)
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
    /// The normal form of the anchored text, and the whitespace that it had at its ends.
    exact: String,
    leading: Vec<char>,
    trailing: Vec<char>,
}

/// The stored cells on one side of the anchored text, in normal form.
struct Cells {
    text: Vec<char>,
    /// The row goes on beyond what is stored.
    is_cut: bool,
}

impl Cells {
    fn new(old: &[char], at: Range<usize>, is_cut: bool) -> Self {
        Cells {
            text: normal_part(old, at),
            is_cut,
        }
    }

    fn has_text(&self) -> bool {
        self.text
            .iter()
            .any(|c| !matches!(c, '|' | '-') && !c.is_whitespace())
    }

    /// `is_next_to` is whether its first argument has the second one on the side next to
    /// the anchored text.
    fn compare(&self, new: &[char], is_next_to: fn(&[char], &[char]) -> bool) -> Part {
        let is_same = if self.is_cut {
            is_next_to(new, &self.text)
        } else {
            new == self.text
        };
        match is_same {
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
    /// The stored context ends in the anchored text's own row, or just after it.
    Unknown,
    /// Their normal form, as far as they are stored.
    Stored(Vec<char>),
}

impl Rows {
    fn new(old: &[char], at: Option<Range<usize>>, is_cut: bool) -> Self {
        let text = at.map_or(Vec::new(), |at| normal_part(old, unquoted(old, at)));
        match (text.is_empty(), is_cut) {
            (false, _) => Rows::Stored(text),
            (true, true) => Rows::Unknown,
            (true, false) => Rows::None,
        }
    }

    /// Like [`Cells::compare`]. `cells` is the result for the cells on this side.
    fn compare(&self, new: &[char], is_next_to: fn(&[char], &[char]) -> bool, cells: Part) -> Part {
        let fits = match self {
            Rows::None => new.is_empty(),
            Rows::Stored(text) => is_next_to(new, text),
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
    /// anchored text isn't from one table. A blank line in it ends a table.
    pub(crate) fn new(old: &[char], at: Range<usize>) -> Option<Self> {
        let is_start_cut = at.start >= MAX_CONTEXT;
        let is_end_cut = old.len() - at.end >= MAX_CONTEXT;
        let anchored = at.clone();
        let at = trim_span(old, at);
        let has_blank_line = old[at.clone()].split(|&c| c == '\n').any(is_blank);
        if has_blank_line || !(0..old.len()).any(|at| is_border(old, at)) {
            return None;
        }

        let start = rows_start(old, &at, is_start_cut);
        let is_cut = is_start_cut && start == 0;
        if !is_cut && !can_begin_table(old, start, is_end_cut) {
            return None;
        }
        let line_break = old[start..at.start].iter().rposition(|&c| c == '\n');
        let row_start = line_break.map_or(start, |i| start + i + 1);
        let before = unquoted(old, row_start..at.start);
        let before = Cells::new(old, before, is_cut && line_break.is_none());
        let above = Rows::new(old, line_break.map(|i| start..start + i), is_cut);

        let end = rows_end(old, at.end, is_end_cut);
        let is_cut = is_end_cut && end == old.len();
        let line_break = old[at.end..end].iter().position(|&c| c == '\n');
        let row_end = line_break.map_or(end, |i| at.end + i);
        let after = Cells::new(old, at.end..row_end, is_cut && line_break.is_none());
        let below = Rows::new(old, line_break.map(|_| row_end + 1..end), is_cut);

        let is_whole_row = [&before, &after]
            .iter()
            .all(|cells| !cells.is_cut && !cells.has_text());
        let mut exact = String::new();
        normalize(old, at.clone(), false, |c, _| exact.push(c));
        Some(TableContext {
            above,
            before,
            after,
            below,
            is_whole_row,
            exact,
            leading: old[anchored.start..at.start].to_vec(),
            trailing: old[at.end..anchored.end].to_vec(),
        })
    }
}

/// Where the table with the anchored text `at` begins in the old text `old`, or the block
/// if there is no header row. If `is_cut`, the first line may lack its beginning, so
/// nothing shows that a block begins or ends with it.
fn rows_start(old: &[char], at: &Range<usize>, is_cut: bool) -> usize {
    let mut begin = line_begin(old, at.start);
    let mut end = first_line_end(old, at.start, at.end);
    loop {
        if is_cut && begin == 0 {
            return 0;
        }
        let line = &old[begin..end];
        let whole_line = begin..line_end(old, begin);
        let next = (whole_line.end + 1).min(old.len());
        let next = next..line_end(old, next);
        let start = if is_table(&old[whole_line], &old[next], begin > 0) {
            Some(markers(line))
        } else if is_cut && line_begin(old, begin - 1) == 0 {
            block_start(line)
        } else {
            first_line_markers(old, begin, end, false)
        };
        if let Some(markers) = start {
            return (begin + markers).min(at.start);
        }
        end = begin - 1;
        begin = line_begin(old, end);
    }
}

/// Whether the block that begins at `start` in the old text `old` is a table. If the end
/// `is_cut`, the delimiter row may be too.
fn can_begin_table(old: &[char], start: usize, is_cut: bool) -> bool {
    let header = line_begin(old, start)..line_end(old, start);
    let next = (header.end + 1).min(old.len());
    let next = next..line_end(old, next);
    let delimiters = &old[next.clone()];
    is_table(&old[header.clone()], delimiters, header.start > 0)
        || (is_cut
            && next.end == old.len()
            && (delimiters.iter()).all(|c| matches!(c, '|' | '-' | ':' | '>') || c.is_whitespace()))
}

/// Where the block with the end `at` of the anchored text ends in the old text `old`. If
/// `is_cut`, the last line may lack its end, so it isn't known to be blank.
fn rows_end(old: &[char], at: usize, is_cut: bool) -> usize {
    let mut line = line_begin(old, at)..line_end(old, at);
    while line.end < old.len() {
        let next = line.end + 1..line_end(old, line.end + 1);
        let is_unsure = is_cut
            && next.end == old.len()
            && is_blank(&old[next.clone()])
            && !is_closed(&old[line.clone()]);
        if !is_unsure && is_last_line(old, line.start, line.end, false) {
            break;
        }
        line = next;
    }
    line.end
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

/// Whether `cell` can be in a delimiter row.
fn is_dashes(cell: &[char]) -> bool {
    cell.contains(&'-') && cell.iter().all(|c| matches!(c, '-' | ':'))
}

/// How many characters of `line` are markers of the blocks that it is in or starts.
fn markers(line: &[char]) -> usize {
    block_start(line).unwrap_or_else(|| quote_markers(line))
}

/// `part` of `text`, which begins at the start of a line, without the block quote markers
/// there.
fn unquoted(text: &[char], part: Range<usize>) -> Range<usize> {
    part.start + quote_markers(&text[part.clone()])..part.end
}

/// How many `>` the markers of `line` have.
fn quote_depth(line: &[char]) -> usize {
    line[..markers(line)].iter().filter(|&&c| c == '>').count()
}

/// The normal form of a part of the context, `at` in `old`.
fn normal_part(old: &[char], at: Range<usize>) -> Vec<char> {
    let mut normal = Vec::with_capacity(at.len());
    normalize(old, at, false, |c, _| normal.push(c));
    trim_dashes(&normal).to_vec()
}

/// Call `push` for each character of the normal form of `text[part]`, with the range of
/// `text` that it stands for. `is_row` is whether `part` is a whole row, so that its first
/// and last cell are whole too.
fn normalize(
    text: &[char],
    part: Range<usize>,
    is_row: bool,
    mut push: impl FnMut(char, Range<usize>),
) {
    let mut begin = part.start;
    loop {
        let end = begin + line_end(&text[begin..part.end], 0);
        let is_first_line = begin == part.start;
        if !is_first_line {
            begin += quote_markers(&text[begin..end]);
        }
        let mut cell = begin;
        while let Some(border) = (cell..end).find(|&at| is_border(text, at)) {
            let is_whole = is_row || !is_first_line || cell > begin;
            normalize_cell(text, cell..border, is_whole, &mut push);
            push('|', border..border + 1);
            cell = border + 1;
        }
        let is_whole = (is_row || !is_first_line || cell > begin) && (is_row || end < part.end);
        normalize_cell(text, cell..end, is_whole, &mut push);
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
    is_whole: bool,
    push: &mut impl FnMut(char, Range<usize>),
) {
    let cell = trim_span(text, cell);
    if is_whole && is_dashes(&text[cell.clone()]) {
        push('-', cell);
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

/// `text` without whitespace, `-` and `:` at its ends. At the end of what is stored, the
/// rest of a delimiter cell can't be told from other text.
fn trim_dashes(text: &[char]) -> &[char] {
    trim_matches(text, |c| matches!(c, '-' | ':') || c.is_whitespace())
}

fn trim(text: &[char]) -> &[char] {
    trim_matches(text, char::is_whitespace)
}

fn trim_matches(text: &[char], is_trimmed: impl Fn(char) -> bool) -> &[char] {
    let Some(start) = text.iter().position(|&c| !is_trimmed(c)) else {
        return &[];
    };
    let end = text.iter().rposition(|&c| !is_trimmed(c)).unwrap_or(start);
    &text[start..=end]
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
    }

    fn normal(text: &str) -> String {
        let chars: Vec<char> = text.chars().collect();
        normal_part(&chars, 0..chars.len()).iter().collect()
    }

    #[test]
    fn the_normal_form_has_no_padding() {
        for (text, expected) in [
            ("| a | b |\n| --- | :-: |\n| c  d |", "|a|b|\n|-|-|\n|c d|"),
            ("|a|b|\n|-|-|\n|c d|", "|a|b|\n|-|-|\n|c d|"),
            ("> | a |\n> | b |", ">|a|\n|b|"),
            // An empty cell isn't the end of a row.
            ("| a | | b |", "|a||b|"),
            ("| a |\n| b |", "|a|\n|b|"),
            // Only cells of nothing but dashes are the same as others.
            ("| -- | a-- | -:b |", "|-|a--|-:b|"),
            ("| a \\| b |", "|a \\| b|"),
            // At the ends, there may be only a part of a cell.
            ("-- | a | --", "|a|"),
            (" a:", "a"),
            ("--- ", ""),
        ] {
            assert_eq!(normal(text), expected, "{text:?}");
        }
    }

    /// Every cell and every row is found where it is, whatever the widths of the columns.
    #[test]
    fn places_in_the_normal_form_are_the_same_ones_in_the_source() {
        let text = "👋\n\n> | é  é |  b | - |\n> |:--|---|-|\n> | |c\\|d|  👋 |\n\n| x |\n| - |\n";
        let chars: Vec<char> = text.chars().collect();
        let tables = Tables::new(&chars);
        for cell in ["é  é", "b", ":--", "c\\|d", "👋 ", " x "] {
            let from = text[..text.rfind(cell).unwrap()].chars().count();
            let at = tables.locate(&chars, from..from + cell.chars().count());
            let at = at.unwrap_or_else(|| panic!("{cell:?} isn't in a table"));
            let source = tables.source[at.start].start..tables.source[at.end - 1].end;
            let source: String = chars[source].iter().collect();
            assert_eq!(source, cell.trim());
        }
        // Not in a table, or not in one.
        assert!(tables.locate(&chars, 0..1).is_none());
        let from_one_to_the_other = 5..chars.len() - 3;
        assert!(tables.locate(&chars, from_one_to_the_other).is_none());
    }

    /// What is stored has the markers of each line, but none of the parts do.
    #[test]
    fn parts_of_the_stored_context_have_no_quote_markers() {
        let old = "| a | b |\n> | - | - |\n> | c | 5 |\n> | d | e |\n";
        let at = old.find('5').unwrap();
        let old: Vec<char> = old.chars().collect();
        let stored = TableContext::new(&old, at..at + 1).unwrap();
        let text = |chars: &[char]| chars.iter().collect::<String>();
        let rows = |rows: &Rows| match rows {
            Rows::Stored(chars) => text(chars),
            _ => panic!("the rows are stored"),
        };
        assert_eq!(rows(&stored.above), "|a|b|\n|-|-|");
        assert_eq!(text(&stored.before.text), "|c|");
        assert_eq!(text(&stored.after.text), "|");
        assert_eq!(rows(&stored.below), "|d|e|");
    }
}
