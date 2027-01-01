//! How well comments and suggestions keep their place in Markdown tables.
//!
//! These tests record what re-anchoring does **today**, right or wrong. A case where
//! it attaches to the wrong cell is [`Wrong`], so that a fix shows up as a
//! changed test. Nothing here says that such a case is how it should be.
//!
//! - One test per kind of edit, on one table, with an anchor on each kind of target.
//! - Small tables in which the context is easily mistaken for that of another cell. Those
//!   that still end up on a wrong cell are in `wrong_today_*`.
//! - Tables in quotes and lists, and text with a `|` that isn't a table.
//! - `counts_on_random_tables`: the same edits on random tables with a fixed seed. To
//!   see its counts, and the smallest wrong example of each edit, run the command below.
//! - `counts_over_several_commits`: the same for comments on tables that are edited again and
//!   again. `prose_anchors.rs` has that for paragraphs.
//!
//!   ```text
//!   cargo test -p verso-core --test table_anchors counts -- --nocapture
//!   ```

mod anchoring;

use std::fmt::Write;
use std::ops::Range;

use serde_json::{json, Value};
use verso_core::anchor::build_anchor;
use verso_core::canon::canonicalize;
use verso_core::objects::Anchor;
use verso_core::reanchor::{anchor_holds_exact, reanchor, AnchorState};

use anchoring::{anchor_of, commit, removed_in, state_of, Course, Rng, COMMITS, FOLLOWED};

// ---------------------------------------------------------------------------
// Tables whose rows and columns can be followed through an edit
// ---------------------------------------------------------------------------

/// The ID of the header row. The first body row has ID 1.
const HEADER: usize = 0;

#[derive(Clone)]
struct Row {
    id: usize,
    cells: Vec<String>,
}

#[derive(Clone)]
struct Table {
    before: String,
    after: String,
    /// The ID of each column, in order.
    cols: Vec<usize>,
    /// The header row, then the body.
    rows: Vec<Row>,
    /// Whether cells are padded to the width of their column, as formatters do.
    padded: bool,
}

/// What an anchor is on, by row and column ID.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    Cell(usize, usize),
    /// The whole line, as `verso comment add --line` or the row's token gives it.
    Line(usize),
    /// From the first cell's text to the last one's, as selected in the browser.
    Selection(usize),
    /// A header cell as selected in the browser, by column. It shows headers in capitals,
    /// so the selected text isn't in the source, and the anchor is on the whole cell: its
    /// `|` and spaces too, and in the last column also the `|` that ends the line.
    HeaderSelection(usize),
}

impl Target {
    fn row(self) -> usize {
        match self {
            Target::Cell(row, _) | Target::Line(row) | Target::Selection(row) => row,
            Target::HeaderSelection(_) => HEADER,
        }
    }

    /// The row and column, unless it is a whole row.
    fn cell(self) -> Option<(usize, usize)> {
        match self {
            Target::Cell(row, col) => Some((row, col)),
            Target::HeaderSelection(col) => Some((HEADER, col)),
            Target::Line(_) | Target::Selection(_) => None,
        }
    }
}

/// The rendered document, with the USV range of each cell's text and of each line.
struct Rendered {
    text: String,
    cells: Vec<(usize, usize, Range<usize>)>,
    lines: Vec<(usize, Range<usize>)>,
}

impl Table {
    fn parse(rows: &[&str]) -> Table {
        let rows: Vec<Row> = rows
            .iter()
            .enumerate()
            .map(|(id, line)| Row {
                id,
                cells: line.split('|').map(|c| c.trim().to_string()).collect(),
            })
            .collect();
        Table {
            before: String::new(),
            after: String::new(),
            cols: (0..rows[0].cells.len()).collect(),
            rows,
            padded: false,
        }
    }

    fn render(&self) -> Rendered {
        let chars = |s: &str| s.chars().count();
        let width = |col: usize| {
            let cells = self.rows.iter().map(|row| chars(&row.cells[col]));
            if self.padded {
                cells.max().unwrap().max(3)
            } else {
                0
            }
        };
        let widths: Vec<usize> = (0..self.cols.len()).map(width).collect();

        let mut out = Rendered {
            text: self.before.clone(),
            cells: Vec::new(),
            lines: Vec::new(),
        };
        let mut at = chars(&self.before);
        for (i, row) in self.rows.iter().enumerate() {
            let line_start = at;
            out.text.push('|');
            at += 1;
            for (col, cell) in row.cells.iter().enumerate() {
                let len = chars(cell);
                let pad = widths[col].saturating_sub(len);
                write!(out.text, " {cell}{} |", " ".repeat(pad)).unwrap();
                out.cells
                    .push((row.id, self.cols[col], at + 1..at + 1 + len));
                at += len + pad + 3;
            }
            out.lines.push((row.id, line_start..at));
            out.text.push('\n');
            at += 1;
            if i == 0 {
                let mut line = "|".to_string();
                for width in &widths {
                    write!(line, " {} |", "-".repeat((*width).max(3))).unwrap();
                }
                line.push('\n');
                at += chars(&line);
                out.text.push_str(&line);
            }
        }
        out.text.push_str(&self.after);
        out
    }

    fn row_index(&self, id: usize) -> usize {
        self.rows.iter().position(|row| row.id == id).unwrap()
    }

    fn col_index(&self, id: usize) -> usize {
        self.cols.iter().position(|&col| col == id).unwrap()
    }

    fn cell(&mut self, row: usize, col: usize) -> &mut String {
        let (row, col) = (self.row_index(row), self.col_index(col));
        &mut self.rows[row].cells[col]
    }

    fn unused_row_id(&self) -> usize {
        self.rows.iter().map(|row| row.id).max().unwrap() + 1
    }

    /// Insert a row at `at`, where 0 is the header.
    fn insert_row(&mut self, at: usize, cells: Vec<String>) {
        let id = self.unused_row_id();
        self.rows.insert(at, Row { id, cells });
    }

    fn remove_row(&mut self, id: usize) {
        self.rows.retain(|row| row.id != id);
    }

    fn insert_col(&mut self, at: usize, cells: Vec<String>) {
        let id = self.cols.iter().max().unwrap() + 1;
        self.cols.insert(at, id);
        for (row, cell) in self.rows.iter_mut().zip(cells) {
            row.cells.insert(at, cell);
        }
    }

    fn remove_col(&mut self, id: usize) {
        let at = self.col_index(id);
        self.cols.remove(at);
        for row in &mut self.rows {
            row.cells.remove(at);
        }
    }

    fn move_col(&mut self, id: usize, to: usize) {
        let from = self.col_index(id);
        let col = self.cols.remove(from);
        self.cols.insert(to, col);
        for row in &mut self.rows {
            let cell = row.cells.remove(from);
            row.cells.insert(to, cell);
        }
    }

    fn sort_by(&mut self, col: usize) {
        let col = self.col_index(col);
        self.rows[1..].sort_by(|a, b| a.cells[col].cmp(&b.cells[col]));
    }

    /// The other columns than `target`'s, or all for a whole row.
    fn other_cols(&self, target: Target) -> Vec<usize> {
        let own = target.cell().map(|(_, col)| col);
        let others = self.cols.iter().copied();
        others.filter(|&col| Some(col) != own).collect()
    }
}

impl Rendered {
    /// The same document in a block quote.
    fn quoted(&self) -> Rendered {
        let mut text = String::new();
        // The new offset of each character, and of the end.
        let mut moved = vec![0; self.text.chars().count() + 1];
        let (mut from, mut to) = (0, 0);
        for line in self.text.split_inclusive('\n') {
            let quote = if line == "\n" { ">" } else { "> " };
            write!(text, "{quote}{line}").unwrap();
            to += quote.len();
            for _ in line.chars() {
                moved[from] = to;
                (from, to) = (from + 1, to + 1);
            }
        }
        moved[from] = to;
        let span = |span: &Range<usize>| moved[span.start]..moved[span.end];
        Rendered {
            text,
            cells: (self.cells.iter())
                .map(|(row, col, at)| (*row, *col, span(at)))
                .collect(),
            lines: (self.lines.iter())
                .map(|(row, at)| (*row, span(at)))
                .collect(),
        }
    }

    /// Where `target` is, or `None` if it was removed.
    fn span(&self, target: Target) -> Option<Range<usize>> {
        let mut of_row = self.cells.iter().filter(|cell| cell.0 == target.row());
        match target {
            Target::Cell(_, col) => of_row.find(|cell| cell.1 == col).map(|c| c.2.clone()),
            Target::Line(row) => {
                let line = self.lines.iter().find(|line| line.0 == row);
                line.map(|line| line.1.clone())
            }
            Target::Selection(_) => {
                let first = of_row.next()?.2.start;
                let last = of_row.next_back()?.2.end;
                Some(first..last)
            }
            Target::HeaderSelection(col) => {
                let cell = of_row.find(|cell| cell.1 == col)?;
                // `| ` is before each cell.
                let next = of_row.next().map(|next| next.2.start - 2);
                let line_end = self.span(Target::Line(HEADER))?.end;
                Some(cell.2.start - 2..next.unwrap_or(line_end))
            }
        }
    }

    /// For each cell that `span` has text of, whether it is part of `target`.
    fn touched(&self, span: &Range<usize>, target: Target) -> Vec<bool> {
        self.cells
            .iter()
            .filter(|(_, _, cell)| span.start < cell.end && cell.start < span.end)
            .map(|&(row, col, _)| match target.cell() {
                Some(cell) => cell == (row, col),
                None => target.row() == row,
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Re-anchoring and its result
// ---------------------------------------------------------------------------

/// Where a re-anchored record is. This goes by the cells whose text its span has some of.
/// So the span can still be shorter than the target, as after a fuzzy match for a row, or
/// begin in the line of dashes. A stale record keeps its original anchor, so for a comment,
/// this goes by the span that made it stale.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    /// Attached to the anchored cell or row, and to no other cell.
    Right,
    /// Stale, with some text of the anchored cell or row, and maybe of other cells.
    /// Or a stale suggestion.
    Stale,
    /// Stale, with no text of the anchored cell or row. Only comments.
    StaleElsewhere,
    Orphaned,
    /// Attached, with text of another cell, or of no cell.
    Wrong,
}

use Outcome::{Orphaned, Right, Stale, StaleElsewhere, Wrong};

/// A comment and a suggestion on `target`, with the anchor that the CLI makes, or the
/// browser. The browser has its own code for that, which `spec/fixtures/anchors.json`
/// keeps the same as `build_anchor`. Only the span can differ, as [`Target`] says.
fn records(old: &Rendered, target: Target) -> [Value; 2] {
    assert_eq!(canonicalize(&old.text), old.text, "not a revision's text");
    let span = old.span(target).unwrap();
    let anchor = build_anchor(&old.text, "rev1", span.start, span.end);
    assert!(!anchor.exact.is_empty() && anchor_holds_exact(&old.text, &anchor));
    [
        json!({ "id": "c", "type": "comment", "status": "active", "anchor": anchor }),
        json!({ "id": "s", "type": "suggestion", "status": "pending", "anchor": anchor }),
    ]
}

fn outcome(after: &Value, new: &Rendered, target: Target) -> Outcome {
    let mut anchor = anchor_of(after);
    let state = state_of(after);
    if state == "stale" {
        anchor = reanchor(&anchor, &new.text, "new").anchor;
    }
    let touched = new.touched(&(anchor.start..anchor.end), target);
    let is_on_target = touched.contains(&true);
    match state {
        "attached" if is_on_target && !touched.contains(&false) => Right,
        "attached" => Wrong,
        "stale" if is_on_target || after["type"] == "suggestion" => Stale,
        "stale" => StaleElsewhere,
        "orphaned" => Orphaned,
        other => panic!("unknown state {other}"),
    }
}

/// The outcomes for a comment and a suggestion on `target` when `old` becomes `new`.
fn reanchor_both(old: &Table, new: &Table, target: Target) -> [Outcome; 2] {
    reanchor_rendered(&old.render(), &new.render(), target)
}

fn reanchor_rendered(old: &Rendered, new: &Rendered, target: Target) -> [Outcome; 2] {
    records(old, target).map(|record| {
        let after = commit(&record, &new.text, "rev2");
        outcome(&after, new, target)
    })
}

// ---------------------------------------------------------------------------
// Each kind of edit on one table
// ---------------------------------------------------------------------------

/// Columns of [`services`].
const SERVICE: usize = 0;
const OWNER: usize = 1;
const READY: usize = 2;
const LIMIT: usize = 3;

/// `Yes` in the third body row; it is in rows 1, 3, 4 and 6.
const REPEATED: Target = Target::Cell(3, READY);
/// `Cho`, in the same row.
const ONCE: Target = Target::Cell(3, OWNER);
const LINE: Target = Target::Line(3);
const SELECTION: Target = Target::Selection(3);
const HEADER_CELL: Target = Target::Cell(HEADER, READY);
const HEADER_SELECTION: Target = Target::HeaderSelection(READY);

fn services() -> Table {
    Table {
        before: "# Services 🚀\n\nWhat runs where.\n\n".to_string(),
        after: "\nAsk the owner before changing a limit.\n".to_string(),
        ..Table::parse(&[
            "Service | Owner | Ready | Limit",
            "auth | Zoë 👋 | Yes | 10",
            "billing | Ben | No | 20",
            "search | Cho | Yes | 10",
            "export | Dee | Yes | n/a",
            "import | Eli | No | 10",
            "audit | Fay | Yes | 30",
        ])
    }
}

fn cells(line: &str) -> Vec<String> {
    line.split('|').map(|c| c.trim().to_string()).collect()
}

/// Assert the outcome of `edit` for each target: for a comment, then a suggestion.
#[track_caller]
fn check(name: &str, edit: impl Fn(&mut Table), expected: &[(Target, Outcome, Outcome)]) {
    let old = services();
    let mut new = old.clone();
    edit(&mut new);
    let actual: Vec<_> = expected
        .iter()
        .map(|&(target, _, _)| {
            let [comment, suggestion] = reanchor_both(&old, &new, target);
            (target, comment, suggestion)
        })
        .collect();
    assert_eq!(actual, expected, "{name}:\n{}", new.render().text);
}

/// A new column, with its header.
fn team() -> Vec<String> {
    cells("Team | red | blue | red | red | blue | green")
}

#[test]
fn row_inserted_above() {
    check(
        "at the top",
        |t| t.insert_row(1, cells("cron | Gus | No | 50")),
        &[
            (REPEATED, Right, Right),
            (ONCE, Right, Right),
            (LINE, Right, Right),
            (SELECTION, Right, Right),
            (HEADER_CELL, Right, Right),
            (HEADER_SELECTION, Right, Right),
        ],
    );
    check(
        "two rows above",
        |t| t.insert_row(2, cells("cron | Gus | No | 50")),
        &[
            (REPEATED, Right, Right),
            (ONCE, Right, Right),
            (LINE, Right, Right),
            (SELECTION, Right, Right),
        ],
    );
}

#[test]
fn row_inserted_directly_above() {
    check(
        "other values",
        |t| t.insert_row(3, cells("cron | Gus | No | 50")),
        &[
            (REPEATED, Right, Right),
            (ONCE, Right, Right),
            (LINE, Right, Right),
            (SELECTION, Right, Right),
        ],
    );
    check(
        "same value",
        |t| t.insert_row(3, cells("cron | Gus | Yes | 10")),
        &[
            (REPEATED, Right, Right),
            (ONCE, Right, Right),
            (LINE, Right, Right),
            (SELECTION, Right, Right),
        ],
    );
}

#[test]
fn row_inserted_directly_below() {
    check(
        "other values",
        |t| t.insert_row(4, cells("cron | Gus | No | 50")),
        &[
            (REPEATED, Right, Right),
            (ONCE, Right, Right),
            (LINE, Right, Right),
            (SELECTION, Right, Right),
        ],
    );
    check(
        "same value",
        |t| t.insert_row(4, cells("cron | Gus | Yes | 10")),
        &[
            (REPEATED, Right, Right),
            (ONCE, Right, Right),
            (LINE, Right, Right),
            (SELECTION, Right, Right),
        ],
    );
}

#[test]
fn row_inserted_further_below() {
    check(
        "at the end",
        |t| t.insert_row(7, cells("cron | Gus | Yes | 10")),
        &[
            (REPEATED, Right, Right),
            (ONCE, Right, Right),
            (LINE, Right, Right),
            (SELECTION, Right, Right),
            (HEADER_CELL, Right, Right),
            (HEADER_SELECTION, Right, Right),
        ],
    );
}

#[test]
fn another_row_removed() {
    check(
        "first",
        |t| t.remove_row(1),
        &[
            (REPEATED, Right, Right),
            (ONCE, Right, Right),
            (LINE, Right, Right),
            (SELECTION, Right, Right),
            (HEADER_CELL, Right, Right),
            (HEADER_SELECTION, Right, Right),
        ],
    );
    check(
        "directly above",
        |t| t.remove_row(2),
        &[
            (REPEATED, Right, Right),
            (ONCE, Right, Right),
            (LINE, Right, Right),
            (SELECTION, Right, Right),
        ],
    );
    check(
        "directly below",
        |t| t.remove_row(4),
        &[
            (REPEATED, Right, Right),
            (ONCE, Right, Right),
            (LINE, Right, Right),
            (SELECTION, Right, Right),
        ],
    );
    check(
        "last",
        |t| t.remove_row(6),
        &[
            (REPEATED, Right, Right),
            (ONCE, Right, Right),
            (LINE, Right, Right),
            (SELECTION, Right, Right),
            (HEADER_CELL, Right, Right),
            (HEADER_SELECTION, Right, Right),
        ],
    );
}

#[test]
fn anchored_row_removed() {
    check(
        "anchored",
        |t| t.remove_row(3),
        &[
            (REPEATED, StaleElsewhere, Stale),
            (ONCE, Orphaned, Orphaned),
            (LINE, Orphaned, Orphaned),
            (SELECTION, Orphaned, Orphaned),
        ],
    );
}

#[test]
fn rows_sorted() {
    check(
        "by service",
        |t| t.sort_by(SERVICE),
        &[
            (REPEATED, StaleElsewhere, Stale),
            (ONCE, Stale, Stale),
            (LINE, Stale, Stale),
            (SELECTION, Stale, Stale),
            (HEADER_CELL, Right, Right),
            (HEADER_SELECTION, Right, Right),
        ],
    );
    check(
        "by ready",
        |t| t.sort_by(READY),
        &[
            (REPEATED, Stale, Stale),
            (ONCE, Stale, Stale),
            (LINE, Stale, Stale),
            (SELECTION, Stale, Stale),
            (HEADER_CELL, Right, Right),
            (HEADER_SELECTION, Right, Right),
        ],
    );
    check(
        "by limit",
        |t| t.sort_by(LIMIT),
        &[
            (REPEATED, StaleElsewhere, Stale),
            (ONCE, Stale, Stale),
            (LINE, Stale, Stale),
            (SELECTION, Stale, Stale),
            (HEADER_CELL, Right, Right),
            (HEADER_SELECTION, Right, Right),
        ],
    );
}

#[test]
fn rows_reordered() {
    check(
        "reversed",
        |t| t.rows[1..].reverse(),
        &[
            (REPEATED, Orphaned, Orphaned),
            (ONCE, Stale, Stale),
            (LINE, Stale, Stale),
            (SELECTION, Stale, Stale),
            (HEADER_CELL, Right, Right),
            (HEADER_SELECTION, Right, Right),
        ],
    );
    check(
        "swapped with the row above",
        |t| t.rows.swap(2, 3),
        &[
            (REPEATED, StaleElsewhere, Stale),
            (ONCE, Stale, Stale),
            (LINE, Stale, Stale),
            (SELECTION, Stale, Stale),
        ],
    );
    check(
        "swapped with the row below",
        |t| t.rows.swap(3, 4),
        &[
            (REPEATED, StaleElsewhere, Stale),
            (ONCE, Stale, Stale),
            (LINE, Stale, Stale),
            (SELECTION, Stale, Stale),
        ],
    );
    check(
        "anchored row to the top",
        |t| t.rows[1..4].rotate_right(1),
        &[
            (REPEATED, StaleElsewhere, Stale),
            (ONCE, Stale, Stale),
            (LINE, Stale, Stale),
            (SELECTION, Stale, Stale),
        ],
    );
    check(
        "anchored row to the end",
        |t| t.rows[3..].rotate_left(1),
        &[
            (REPEATED, StaleElsewhere, Stale),
            (ONCE, Stale, Stale),
            (LINE, Stale, Stale),
            (SELECTION, Stale, Stale),
        ],
    );
}

#[test]
fn column_added() {
    check(
        "first",
        |t| t.insert_col(0, team()),
        &[
            (REPEATED, Stale, Stale),
            (ONCE, Stale, Stale),
            (LINE, Stale, Stale),
            (SELECTION, Stale, Stale),
            (HEADER_CELL, Right, Right),
            (HEADER_SELECTION, Right, Right),
        ],
    );
    check(
        "directly before",
        |t| t.insert_col(READY, team()),
        &[
            (REPEATED, Stale, Stale),
            (ONCE, Stale, Stale),
            (LINE, Stale, Stale),
            (SELECTION, Stale, Stale),
            (HEADER_CELL, Right, Right),
            (HEADER_SELECTION, Right, Right),
        ],
    );
    check(
        "directly after",
        |t| t.insert_col(READY + 1, team()),
        &[
            (REPEATED, Stale, Stale),
            (ONCE, Stale, Stale),
            (LINE, Stale, Stale),
            (SELECTION, Stale, Stale),
            (HEADER_CELL, Right, Right),
            (HEADER_SELECTION, Right, Right),
        ],
    );
    check(
        "last",
        |t| t.insert_col(4, team()),
        &[
            (REPEATED, Stale, Stale),
            (ONCE, Stale, Stale),
            (LINE, Stale, Stale),
            (SELECTION, Stale, Stale),
            (HEADER_CELL, Right, Right),
            (HEADER_SELECTION, Right, Right),
        ],
    );
}

#[test]
fn another_column_removed() {
    check(
        "first",
        |t| t.remove_col(SERVICE),
        &[
            (REPEATED, Orphaned, Orphaned),
            (ONCE, Stale, Stale),
            (LINE, Orphaned, Orphaned),
            (SELECTION, Orphaned, Orphaned),
            (HEADER_CELL, Right, Right),
            (HEADER_SELECTION, Right, Right),
        ],
    );
    check(
        "last",
        |t| t.remove_col(LIMIT),
        &[
            (REPEATED, Stale, Stale),
            (ONCE, Stale, Stale),
            (LINE, Stale, Stale),
            (SELECTION, Stale, Stale),
            (HEADER_CELL, Right, Right),
            (HEADER_SELECTION, Right, Right),
        ],
    );
}

#[test]
fn anchored_column_removed() {
    check(
        "ready",
        |t| t.remove_col(READY),
        &[
            (REPEATED, Orphaned, Orphaned),
            (HEADER_CELL, Orphaned, Orphaned),
            (HEADER_SELECTION, Orphaned, Orphaned),
        ],
    );
    check(
        "owner",
        |t| t.remove_col(OWNER),
        &[(ONCE, Orphaned, Orphaned)],
    );
}

#[test]
fn column_moved() {
    check(
        "anchored to the front",
        |t| t.move_col(READY, 0),
        &[
            (REPEATED, Orphaned, Orphaned),
            (ONCE, Stale, Stale),
            (LINE, Orphaned, Orphaned),
            (SELECTION, Orphaned, Orphaned),
            (HEADER_CELL, Stale, Stale),
            (HEADER_SELECTION, Stale, Stale),
        ],
    );
    check(
        "another to the end",
        |t| t.move_col(SERVICE, 3),
        &[
            (REPEATED, Stale, Stale),
            (ONCE, Stale, Stale),
            (LINE, Orphaned, Orphaned),
            (SELECTION, Orphaned, Orphaned),
            (HEADER_CELL, Stale, Stale),
            (HEADER_SELECTION, Stale, Stale),
        ],
    );
}

#[test]
fn column_widths_changed() {
    check(
        "padded",
        |t| t.padded = true,
        &[
            (REPEATED, Right, Right),
            (ONCE, Right, Right),
            (LINE, Right, Right),
            (SELECTION, Right, Right),
            (HEADER_CELL, Right, Right),
            (HEADER_SELECTION, Right, Right),
        ],
    );
}

#[test]
fn another_cell_of_the_row_edited() {
    check(
        "before",
        |t| *t.cell(3, SERVICE) = "lookup".to_string(),
        &[
            (REPEATED, Right, Right),
            (ONCE, Right, Right),
            (LINE, Orphaned, Orphaned),
            (SELECTION, Orphaned, Orphaned),
        ],
    );
    check(
        "after",
        |t| *t.cell(3, LIMIT) = "20".to_string(),
        &[
            (REPEATED, Right, Right),
            (ONCE, Right, Right),
            (LINE, Right, Stale),
            (SELECTION, Right, Stale),
        ],
    );
    check(
        "on both sides",
        |t| {
            *t.cell(3, SERVICE) = "lookup".to_string();
            *t.cell(3, LIMIT) = "20".to_string();
        },
        &[
            (REPEATED, Stale, Stale),
            (ONCE, Stale, Stale),
            (LINE, Orphaned, Orphaned),
            (SELECTION, Orphaned, Orphaned),
        ],
    );
}

/// The outcomes for `target` after each of `tables`, committed one after another: for a
/// comment, then a suggestion.
fn over_commits(old: &Table, tables: &[&Table], target: Target) -> [Vec<Outcome>; 2] {
    records(&old.render(), target).map(|mut record| {
        let mut outcomes = Vec::new();
        for (i, table) in tables.iter().enumerate() {
            let new = table.render();
            record = commit(&record, &new.text, &format!("rev{}", i + 2));
            outcomes.push(outcome(&record, &new, target));
        }
        outcomes
    })
}

/// A comment is rewritten when what is around it changes, even if it stays where it is. So
/// each edit is compared with the table before it, and not with the one that the comment was
/// made on.
#[test]
fn edits_after_a_comment_do_not_add_up_over_commits() {
    let old = Table::parse(&[
        "Task | Owner | Status | Notes",
        "Login | Ann | open | none",
        "Search | Bob | open | none",
        "Export | Cat | open | none",
    ]);
    let mut second = old.clone();
    *second.cell(3, 2) = "done".to_string();
    let mut third = second.clone();
    *third.cell(2, 2) = "done".to_string();
    let mut fourth = third.clone();
    *fourth.cell(1, 2) = "done".to_string();
    for col in [0, 1] {
        let target = Target::Cell(2, col);
        let outcomes = over_commits(&old, &[&second, &third, &fourth], target);
        assert_eq!(outcomes, [[Right; 3], [Right; 3]]);
        // One commit with the first two edits is still too much.
        assert_eq!(reanchor_both(&old, &third, target), [Stale, Stale]);
    }
}

/// If the row is removed after such edits, the comment doesn't go to another one with the
/// same value. It is attached again when the row is back.
#[test]
fn row_removed_after_edits_over_several_commits() {
    let old = services();
    let mut second = old.clone();
    *second.cell(4, LIMIT) = "15".to_string();
    let mut third = second.clone();
    *third.cell(3, OWNER) = "Gus".to_string();
    let mut removed = third.clone();
    removed.remove_row(3);
    let mut later = removed.clone();
    *later.cell(4, LIMIT) = "25".to_string();
    let outcomes = over_commits(&old, &[&second, &third, &removed, &later, &third], REPEATED);
    assert_eq!(
        outcomes,
        [
            [Right, Right, StaleElsewhere, StaleElsewhere, Right],
            [Right, Right, Stale, Stale, Right],
        ]
    );
}

#[test]
fn anchored_cell_edited() {
    check(
        "the repeated value to another",
        |t| *t.cell(3, READY) = "No".to_string(),
        &[(REPEATED, Orphaned, Orphaned)],
    );
    check(
        "the repeated value made longer",
        |t| *t.cell(3, READY) = "Yes, since May".to_string(),
        &[(REPEATED, Right, Right)],
    );
    check(
        "the single value to another",
        |t| *t.cell(3, OWNER) = "Gus".to_string(),
        &[(ONCE, Orphaned, Orphaned)],
    );
    check(
        "the single value made longer",
        |t| *t.cell(3, OWNER) = "Cho and Gus".to_string(),
        &[(ONCE, Right, Right)],
    );
    check(
        "the header renamed",
        |t| *t.cell(HEADER, READY) = "Live".to_string(),
        &[
            (HEADER_CELL, Orphaned, Orphaned),
            (HEADER_SELECTION, Orphaned, Orphaned),
        ],
    );
}

/// `services` with a copy of the anchored row at `at`, and then without row `removed`.
#[track_caller]
fn check_twins(at: usize, removes_copy: bool, expected: [[Outcome; 2]; 4]) {
    let mut old = services();
    let copy = old.unused_row_id();
    let row = old.rows[3].cells.clone();
    old.insert_row(at, row);
    let mut new = old.clone();
    new.remove_row(if removes_copy { copy } else { 3 });
    let targets = [REPEATED, ONCE, LINE, SELECTION];
    let actual = targets.map(|target| reanchor_both(&old, &new, target));
    assert_eq!(actual, expected, "{}", new.render().text);
}

#[test]
fn one_of_two_identical_rows_removed() {
    // The other one, directly below and at the end.
    check_twins(4, true, [[Right, Right]; 4]);
    check_twins(7, true, [[Right, Right]; 4]);
    // The anchored one, with the other one at the end.
    check_twins(7, false, [[StaleElsewhere, Stale]; 4]);
}

/// If the two rows are adjacent, the text doesn't tell which one was removed. So this is
/// the price for the other case, in which the anchored one is still there.
#[test]
fn wrong_today_identical_row_directly_below_after_the_anchored_one_is_removed() {
    check_twins(4, false, [[Wrong, Wrong]; 4]);
}

// ---------------------------------------------------------------------------
// Cells whose context is easily mistaken for another one's
// ---------------------------------------------------------------------------

/// Assert the outcomes for a comment and a suggestion on `target` after `edit`, also if the
/// table is in a block quote.
#[track_caller]
fn check_small(rows: &[&str], edit: impl Fn(&mut Table), target: Target, expected: [Outcome; 2]) {
    let old = Table::parse(rows);
    let mut new = old.clone();
    edit(&mut new);
    let (old, new) = (old.render(), new.render());
    for (old, new) in [(old.quoted(), new.quoted()), (old, new)] {
        let actual = reanchor_rendered(&old, &new, target);
        assert_eq!(actual, expected, "{}", new.text);
    }
}

/// Stale, and for a comment, on another cell.
const STALE: [Outcome; 2] = [StaleElsewhere, Stale];

// In the last cell of a table, only ` |` is after the text. That fits after every cell.

const TWO_ROWS: &[&str] = &["Task | Done", "a | Yes", "b | Yes"];
const LAST_CELL: Target = Target::Cell(2, 1);

#[test]
fn last_cell_when_its_row_is_removed() {
    check_small(TWO_ROWS, |t| t.remove_row(2), LAST_CELL, STALE);
}

#[test]
fn last_cell_when_it_is_edited() {
    let edit = |t: &mut Table| *t.cell(2, 1) = "No".to_string();
    check_small(TWO_ROWS, edit, LAST_CELL, STALE);
}

#[test]
fn last_cell_when_rows_are_swapped() {
    check_small(TWO_ROWS, |t| t.rows.swap(1, 2), LAST_CELL, STALE);
}

#[test]
fn last_cell_when_a_similar_row_is_inserted_directly_above() {
    let edit = |t: &mut Table| t.insert_row(2, cells("c | Yes"));
    check_small(TWO_ROWS, edit, LAST_CELL, [Right; 2]);
}

#[test]
fn last_cell_when_its_column_is_removed() {
    let rows = &["Task | Done | Live", "a | No | No", "b | Yes | Yes"];
    check_small(rows, |t| t.remove_col(2), Target::Cell(2, 2), STALE);
}

/// No content changes here, only spaces and dashes.
#[test]
fn last_cell_when_only_column_widths_change() {
    let rows = &[
        "Service | Owner | Days",
        "audit | Ravi | 10",
        "proxy | Zoë | 30",
        "reports | Fay | 5",
        "cache | Cho | 5",
    ];
    check_small(rows, |t| t.padded = true, Target::Cell(4, 2), [Right; 2]);
}

/// A cell of nothing but dashes is one like any other, however many it has.
#[test]
fn cells_of_dashes_when_only_column_widths_change() {
    let rows = &[
        "Name | Size | Days",
        "a | 1 | --",
        "b | -- | 5",
        "--- | - | --",
    ];
    for (row, col) in [(1, 2), (2, 1), (3, 0), (3, 1), (3, 2)] {
        let edit = |t: &mut Table| {
            t.padded = true;
            *t.cell(HEADER, 1) = "Size in MB".to_string();
        };
        check_small(rows, edit, Target::Cell(row, col), [Right; 2]);
    }
    let edit = |t: &mut Table| t.padded = true;
    check_small(rows, edit, Target::Selection(3), [Right; 2]);
}

/// The same if there is no `|` next to the cell, or if it is out of reach.
#[test]
fn cells_of_dashes_at_the_edge_of_what_is_stored() {
    let pad = |n: usize| " ".repeat(n);
    let dash = |n: usize| "-".repeat(n);
    // No `|` at the ends of a row.
    let table = |n: usize| {
        let (p, d) = (pad(n), dash(n));
        format!("a{p} | b\n---{d} | ---\n--{p} | 1\n[[--]]{p} | 2\n--{p} | 3\n")
    };
    check_marked(&table(0), &table(40), "attached");
    // More padding than is stored.
    let table = |n: usize, m: usize| {
        let (p, d, q, e) = (pad(n), dash(n), pad(m), dash(m));
        format!("| a{p} | b{q} |\n| -{d} | -{e} |\n| d{p} | [[--]]{q} |\n| e{p} | 1{q} |\n")
    };
    check_marked(&table(0, 70), &table(60, 75), "attached");
    // An escaped `|` is no border.
    let table = |n: usize| {
        let (p, d) = (pad(n), dash(n));
        format!("| a{p} | b |\n| -{d} | - |\n| c{p} | 5 |\n| x \\| [[--]]{p} | 1 |\n| d{p} | 2 |\n")
    };
    check_marked(&table(0), &format!("New.\n\n{}", table(40)), "attached");
}

/// Only in the delimiter row, the number of dashes doesn't count. In other rows, cells with
/// more of them are other cells.
#[test]
fn rows_that_differ_in_the_number_of_dashes() {
    let piped = ("| K | V | Done |\n| - | - | - |\n", "| B | 1 | No |\n");
    let plain = ("K | V | Done\n--- | --- | ---\n", "B | 1 | No\n");
    for ((start, end), first, second) in [
        (piped, "| A | - | Yes |\n", "| A | --- | Yes |\n"),
        (piped, "| - | A | Yes |\n", "| --- | A | Yes |\n"),
        (piped, "| A | :-- | Yes |\n", "| A | --: | Yes |\n"),
        (plain, "A | - | Yes\n", "A | --- | Yes\n"),
        (plain, "-- | A | Yes\n", "--- | A | Yes\n"),
    ] {
        for (kept, removed) in [(first, second), (second, first)] {
            let mark = |row: &str| row.replace("Yes", "[[Yes]]");
            let old = format!("{start}{kept}{}{end}", mark(removed));
            check_marked(&old, &format!("{start}{}{end}", mark(kept)), "stale");
        }
    }
}

/// Cells of the delimiter row are followed when the columns get wider, also with the borders
/// next to them. A part of such a cell stays a part.
#[test]
fn cells_of_the_delimiter_row() {
    let old = "| Task | Done | Note |\n| --- | --- | :-: |\n| a | Yes | x |\n";
    let new = "| Task  | Done  | Note  |\n| ----- | ----- | :---: |\n| a     | Yes   | x     |\n";
    for (old_row, new_row) in [
        ("| --- | [[---]] | :-: |", "| ----- | [[-----]] | :---: |"),
        ("| --- [[| ---]] | :-: |", "| ----- [[| -----]] | :---: |"),
        ("| --- | [[--- |]] :-: |", "| ----- | [[----- |]] :---: |"),
        ("[[| --- | --- | :-: |]]", "[[| ----- | ----- | :---: |]]"),
        ("| -[[-- | ---]] | :-: |", "| ---[[-- | ---]]-- | :---: |"),
        ("| [[--- | --]]- | :-: |", "| --[[--- | --]]--- | :---: |"),
    ] {
        let old = old.replace("| --- | --- | :-: |", old_row);
        let new = new.replace("| ----- | ----- | :---: |", new_row);
        let ((old, from), (new, to)) = (marked(&old), marked(&new));
        let result = reanchor(
            &build_anchor(&old, "rev1", from.start, from.end),
            &new,
            "rev2",
        );
        assert_eq!(result.state, AnchorState::Attached, "{old_row}");
        assert_eq!(result.anchor.start..result.anchor.end, to, "{old_row}");
    }
}

/// A row of nothing but dashes looks like the delimiter row, which is where it was if it is
/// removed and was the first one.
#[test]
fn row_of_dashes_when_it_is_removed() {
    for cell in ["-", "--", "---"] {
        let row = format!("{cell} | {cell} | {cell}");
        for rows in [
            vec!["Task | Mon | Tue", &row, "a | 1 | 2"],
            vec!["Task | Mon | Tue", &row],
        ] {
            let old = Table::parse(&rows);
            let mut padded = old.clone();
            padded.padded = true;
            // So wide that after the first column, nothing above the row is stored.
            let mut wide = padded.clone();
            *wide.cell(HEADER, 0) = "Task ".repeat(16).trim().to_string();
            for old in [old, padded, wide] {
                let mut new = old.clone();
                new.remove_row(1);
                for target in [Target::Cell(1, 0), Target::Cell(1, 1), Target::Cell(1, 2)] {
                    let outcomes = reanchor_both(&old, &new, target);
                    let is_wrong = outcomes.iter().any(|o| matches!(o, Right | Wrong));
                    assert!(!is_wrong, "{target:?} {outcomes:?}:\n{}", old.render().text);
                }
            }
        }
    }
}

/// Dashes can also be only a part of a cell, or of the anchored text.
#[test]
fn dashes_next_to_other_text_when_only_column_widths_change() {
    for cells in [
        "[[--]] x | 1",
        "x [[--]] | 1",
        "[[-- | 1]]",
        "x [[-- | 1]]",
        "1 | [[--]] x",
        "1 | x [[--]]",
        "[[1 | --]]",
        "[[1 | --]] x",
    ] {
        // Another row has the same text, and so much padding is new that nothing but the
        // cells and rows around it tell which one it is.
        let same = cells.replace("[[", "").replace("]]", "");
        let table = |pad: &str| {
            let dashes = pad.replace(' ', "-");
            format!(
                "| K{pad} | A | B | L{pad} |\n| -{dashes} | - | - | -{dashes} |\n\
                 | a{pad} | {same} | c{pad} |\n| b{pad} | {cells} | d{pad} |\n| e{pad} | 5 | 6 | f{pad} |\n"
            )
        };
        let (old, new) = (table(""), table(&" ".repeat(40)));
        check_marked(&old, &new, "attached");
    }
    // The cells of dashes at the start and the end of a row, with no `|` outside of them.
    let old = "a | b | c\n--- | --- | ---\n-- | [[No]] | --\n-- | No | 1\n1 | No | --\n";
    let new = "a   | b   | c\n--- | --- | ---\n--  | [[No]]  | --\n--  | No  | 1\n1   | No  | --\n";
    check_marked(old, new, "attached");
}

/// The dashes of a cell stand for no value, so they aren't the `-` of a negative number.
#[test]
fn cell_of_dashes_when_it_is_edited() {
    let rows = &["Name | Size", "a | 1", "b | --", "c | 3"];
    let edit = |t: &mut Table| {
        t.padded = true;
        *t.cell(2, 1) = "-1".to_string();
    };
    check_small(rows, edit, Target::Cell(2, 1), [Orphaned; 2]);
}

/// Away from the end of the table, the row above has the same value, and after the
/// edit also the same text after it.
#[test]
fn last_column_when_the_row_is_removed() {
    let rows = &["Task | Done", "a | Yes", "b | Yes", "c | No"];
    check_small(rows, |t| t.remove_row(2), Target::Cell(2, 1), STALE);
}

/// The same the other way round: the row below has the same first cell.
#[test]
fn first_column_when_the_row_is_removed() {
    let rows = &["Team | Task", "red | a", "blue | b", "blue | c"];
    check_small(rows, |t| t.remove_row(2), Target::Cell(2, 0), STALE);
}

/// The new row has the same first cell, and is where the anchored one was.
#[test]
fn first_column_when_a_similar_row_is_inserted_directly_above() {
    let rows = &["Team | Task", "red | a", "blue | b"];
    let edit = |t: &mut Table| t.insert_row(1, cells("red | c"));
    check_small(rows, edit, Target::Cell(1, 0), [Right; 2]);
}

/// The header row counts as such, even if its text is also in the body.
#[test]
fn header_when_the_first_row_is_the_same() {
    let rows = &["Yes | No", "Yes | No", "a | b"];
    check_small(
        rows,
        |t| t.remove_row(1),
        Target::Cell(HEADER, 0),
        [Right; 2],
    );
    let edit = |t: &mut Table| t.insert_row(1, cells("c | d"));
    check_small(rows, edit, Target::Cell(1, 0), [Right; 2]);
}

/// Every value is the same, so only the empty cells and the edges of the table say where
/// each one is.
#[test]
fn cells_with_nothing_but_empty_ones_around_them() {
    let rows = &["A | B | C", " | x | ", "x | | ", " | | x"];
    for (row, col) in [(1, 1), (2, 0), (3, 2)] {
        let target = Target::Cell(row, col);
        check_small(rows, |t| t.padded = true, target, [Right; 2]);
        let edit = |t: &mut Table| t.before = "New.\n\n".to_string();
        check_small(rows, edit, target, [Right; 2]);
    }
}

/// The row that took the place of the anchored one differs from it, but only in cells
/// after the anchored one. The row is so long that hardly any of the next one is stored, and
/// that is the same too. So this looks as if those cells had been edited.
#[test]
fn wrong_today_long_row_before_a_similar_one_is_removed() {
    let rows = &[
        "Public | Limit | Notes | Days",
        "No | 20 | moved to the other team in the middle, May | 30",
        "No | 10 | owned by two teams, but only one is on call | 10",
        "No | 50 | to be replaced | 1",
    ];
    let edit = |t: &mut Table| t.remove_row(1);
    check_small(rows, edit, Target::Cell(1, 0), [Wrong; 2]);
}

/// All that is stored around the anchored cell is the padding of the columns next to it. In
/// an aligned table, all rows are equally long, so when a row above is removed, the next row
/// is where the anchored one was, with the same padding. This looks as if nothing had
/// changed.
#[test]
fn wrong_today_cell_between_wide_columns_when_a_row_above_is_removed() {
    let wide = |name: &str| format!("{name}{}", "x".repeat(80 - name.len()));
    let header = format!("{} | Ready | {}", wide("Name"), wide("Notes"));
    let mut old = Table::parse(&[&header, "Alpha | No | ", "Gamma | No | ", "Delta | No | "]);
    old.padded = true;
    let mut new = old.clone();
    new.remove_row(1);
    let outcomes = reanchor_both(&old, &new, Target::Cell(2, 1));
    assert_eq!(outcomes, [Wrong; 2]);
}

/// The text of the row stays the same here, so it doesn't tell which cell is which.
#[test]
fn wrong_today_two_columns_with_the_same_value_are_swapped() {
    let rows = &["Public | Ready | Task", "Yes | No | a", "No | No | b"];
    let edit = |t: &mut Table| t.move_col(1, 0);
    check_small(rows, edit, Target::Cell(2, 1), [Wrong; 2]);
}

/// A comment that is stale because of another cell keeps its own context. So the next commit
/// doesn't attach it there, however often that cell and what is around it stay as they are.
#[test]
fn stale_comment_is_not_attached_to_another_cell_by_the_next_commit() {
    let old = services();
    let mut removed = old.clone();
    removed.remove_row(REPEATED.row());
    let mut third = removed.clone();
    third.after.push_str("\nOne more line.\n");
    let mut fourth = third.clone();
    fourth.before.push_str("One more line.\n\n");

    let outcomes = over_commits(&old, &[&removed, &third, &fourth], REPEATED);
    assert_eq!(outcomes, [[StaleElsewhere; 3], [Stale; 3]]);
}

// ---------------------------------------------------------------------------
// What is a table, and what isn't
// ---------------------------------------------------------------------------

/// `text` without its `[[` and `]]`, and the USV range between them.
fn marked(text: &str) -> (String, Range<usize>) {
    let (before, rest) = text.split_once("[[").unwrap();
    let (exact, after) = rest.split_once("]]").unwrap();
    let start = before.chars().count();
    let end = start + exact.chars().count();
    (format!("{before}{exact}{after}"), start..end)
}

/// Re-anchor a comment and a suggestion from the text between `[[` and `]]` in `old`.
/// Assert that they get `state`, and that the text between `[[` and `]]` in `new` is what
/// the comment is on then, or was found for it if it is stale.
#[track_caller]
fn check_marked(old: &str, new: &str, state: &str) {
    let ((old, from), (new, to)) = (marked(old), marked(new));
    assert_eq!(canonicalize(&old), old);
    assert_eq!(canonicalize(&new), new);
    let anchor = build_anchor(&old, "rev1", from.start, from.end);
    for kind in ["comment", "suggestion"] {
        let status = if kind == "comment" {
            "active"
        } else {
            "pending"
        };
        let record = json!({ "id": "x", "type": kind, "status": status, "anchor": anchor });
        let after = commit(&record, &new, "rev2");
        assert_eq!(state_of(&after), state, "{kind}:\n{old}\n=>\n{new}");
        let mut now = anchor_of(&after);
        if state == "stale" {
            assert_eq!(after["anchor"], record["anchor"], "it was moved");
            if kind == "suggestion" {
                continue;
            }
            now = reanchor(&now, &new, "rev2").anchor;
        }
        assert_eq!(now.start..now.end, to, "{kind}:\n{old}\n=>\n{new}");
    }
}

/// A small table with the same value in two rows, and what a formatter makes of it.
const COMPACT: [&str; 4] = [
    "| Task | Done |",
    "| --- | :-: |",
    "| first \\| 1st | Yes |",
    "| `b` | [[Yes]] |",
];
const PADDED: [&str; 4] = [
    "| Task         | Done |",
    "| ------------ | :--: |",
    "| first \\| 1st | Yes  |",
    "| `b`          | [[Yes]]  |",
];
const REMOVED: [&str; 3] = [COMPACT[0], COMPACT[1], "| first \\| 1st | [[Yes]] |"];

/// `lines`, the first one after `first` and the others after `rest`.
fn nested(lines: &[&str], first: &str, rest: &str) -> String {
    let mut text = String::new();
    for (i, line) in lines.iter().enumerate() {
        let prefix = if i == 0 { first } else { rest };
        writeln!(text, "{prefix}{line}").unwrap();
    }
    text
}

#[test]
fn tables_in_other_blocks() {
    for (first, rest) in [
        ("", ""),
        ("> ", "> "),
        ("> > ", "> > "),
        ("- ", "  "),
        ("1. ", "   "),
        ("- [ ] ", "  "),
        ("> - ", ">   "),
        // Right after a paragraph.
        ("See below:\n", ""),
        ("- See below:\n  ", "  "),
        // A code block isn't parsed, so a table in one counts too.
        ("```\n", ""),
    ] {
        let old = nested(&COMPACT, first, rest);
        check_marked(&old, &nested(&PADDED, first, rest), "attached");
        check_marked(&nested(&PADDED, first, rest), &old, "attached");
        check_marked(&old, &nested(&REMOVED, first, rest), "stale");
        // Moved, and re-anchored once more from there.
        check_marked(&old, &format!("New.\n\n{old}"), "attached");
    }
}

#[test]
fn tables_without_outer_pipes() {
    let old = "Task | Done\n--- | ---\na | Yes\nb | [[Yes]]\n";
    let padded = "Task | Done\n---- | ----\na    | Yes\nb    | [[Yes]]\n";
    check_marked(old, padded, "attached");
    check_marked(old, "Task | Done\n--- | ---\na | [[Yes]]\n", "stale");
}

/// The `|` in a code span ends the cell, unless it is escaped.
#[test]
fn cells_with_code() {
    let old = "| Run | Ok |\n| --- | --- |\n| `a \\| b` | Yes |\n| `c \\| d` | [[Yes]] |\n";
    let padded =
        "| Run      | Ok  |\n| -------- | --- |\n| `a \\| b` | Yes |\n| `c \\| d` | [[Yes]] |\n";
    let edited = "| Run | Ok |\n| --- | --- |\n| `a \\| b` | Yes |\n| `c \\| e` | [[Yes]] |\n";
    check_marked(old, padded, "attached");
    check_marked(old, edited, "attached");
}

/// A table can have its header again further down, or another row of dashes. That isn't
/// the start of a new table.
#[test]
fn tables_with_a_row_of_dashes_in_the_middle() {
    let start = "| Service | Status |\n| --- | --- |\n| auth | Yes |\n";
    let old = format!("{start}| Service | [[Status]] |\n| --- | --- |\n| cache | No |\n");
    for moved in [
        "Text.\n\n",
        "A longer paragraph that is directly above the table.\n\n",
    ] {
        check_marked(&old, &format!("{moved}{old}"), "attached");
    }
    let last = "| --- | --- | --- |\n| c | No | you |\n";
    let old = format!(
        "| Task | Done | Who |\n| - | - | - |\n| a | Yes | me |\n| [[b]] | Yes | me |\n{last}"
    );
    check_marked(&old, &old.replace("[[b]] | Yes", "[[b]] | No"), "attached");
    // With so much before it that the header isn't stored.
    let row = "| another task | Yes | somebody else |\n";
    let old = old.replacen("| a |", &format!("{row}{row}| a |"), 1);
    check_marked(&old, &old.replace("[[b]] | Yes", "[[b]] | No"), "attached");
}

/// Text with a `|` that isn't in a table is compared by the rules for other text: what is
/// after `Yes` in the last line fits after the other one too.
#[test]
fn text_with_pipes_that_is_not_a_table() {
    for delimiters in [
        "",                    // None.
        "| --- |\n",           // Fewer cells than the header.
        "| --- | --- | - |\n", // More.
        "| --- | -+- |\n",     // Other characters.
        "| --- | |\n",         // An empty cell.
        "\n| --- | --- |\n",   // Not directly after the header.
    ] {
        let start = format!("| Task | Done |\n{delimiters}| a |");
        let old = format!("{start} Yes |\n| b | [[Yes]] |\n");
        check_marked(&old, &format!("{start} [[Yes]] |\n"), "attached");
    }
    // Neither is a paragraph next to a table that has the same text.
    let table = "| a | Yes |\n| --- | --- |\n| b | Yes |\n";
    let old = format!("a | [[Yes]] | c\n\n{table}");
    check_marked(&old, &format!("{table}\na | [[Yes]] | c\n"), "attached");
}

/// If no row of dashes is stored, the anchored text can be from a paragraph with a `|`, not
/// from a table. As long as that is still there with some of the text around it, a table with
/// the same text isn't taken for it.
#[test]
fn text_with_pipes_when_a_table_has_the_same_row() {
    let (p, q) = ("p".repeat(70), "q".repeat(70));
    let text = format!("{p} | a | [[Yes]] | b | {q}");
    let plain = format!("{p} | a | Yes | b | {q}");
    let table = format!("\n| A | B | C | D | E |\n| - | - | - | - | - |\n| {plain} |\n");
    let padded = table
        .replace("| a |", "| a   |")
        .replace("| b |", "| b   |");
    for table in [&table, &padded] {
        let old = format!("{text}\n{table}");
        for new in [
            text.clone(),
            text.replace("| qqq", "| new qqq"),
            text.replace("ppp |", "ppp new |"),
        ] {
            check_marked(&old, &format!("New.\n\n{new}\n{table}"), "attached");
            let long = "A long paragraph. ".repeat(30) + "End.";
            check_marked(&old, &format!("{long}\n\n{new}\n{table}"), "attached");
        }
    }
}

/// The price of that: if other text has some of a row, an anchor in the table isn't sure of its
/// cell any more when the widths change, unless the row of dashes is stored.
#[test]
fn row_of_a_table_when_other_text_has_some_of_it() {
    let table = |w: usize, rows: &[&str]| {
        let row = |a: &str, b: &str, c: &str| format!("| {a:w$} | {b} | {c:w$} |\n");
        let head = row("Task", "Who", "Done") + &row("---", "---", "---");
        head + &rows.iter().map(|a| row(a, "Bob", "No")).collect::<String>()
            + &row("Import", "[[Dan]]", "Yes")
    };
    for (rows, state) in [
        (&["Search", "Export", "Share"][..], "stale"),
        (&[], "attached"),
    ] {
        let doc = |w| table(w, rows) + "\nStill to test: Dan | Yes |\n";
        check_marked(&doc(0), &format!("New.\n\n{}", doc(24)), state);
    }
}

/// The same if what is stored begins with a thematic break, which isn't a row of dashes.
#[test]
fn text_with_pipes_after_a_thematic_break() {
    let text = |yes: &str| format!("{} | a | {yes} | b\nc | d | No | e", "p".repeat(53));
    let table = format!("A | B | C | D\n--- | --- | --- | ---\n{}\n", text("Yes"));
    let (old, at) = marked(&format!("---\n{}\n\n{table}", text("[[Yes]]")));
    let anchor = build_anchor(&old, "rev1", at.start, at.end);
    let comment = json!({ "id": "x", "type": "comment", "status": "active", "anchor": anchor });
    // When it moves, 64 characters are stored, also those of other blocks.
    let comment = commit(&comment, &format!("New.\n\n{old}"), "rev2");
    let anchor = anchor_of(&comment);
    assert!(anchor.prefix.starts_with("---\n"), "{anchor:?}");
    let after = anchor_of(&commit(&comment, &format!("Newer.\n\n{old}"), "rev3"));
    assert_eq!(after.start..after.end, at.start + 8..at.end + 8);
}

/// Text outside of the tables isn't taken for the anchored one if it is in another word, if
/// only the `|` next to it is the same, or if the anchored one is known to be in a table.
#[test]
fn text_in_a_table_when_there_is_similar_text_with_pipes() {
    let table = |a: usize, b: &str| {
        let row = format!("| {:a$} | [[{b} | Yes]] | x |\n", "a");
        format!("| K | V | N | O |\n| - | - | - | - |\n{row}")
    };
    let new = format!("Say a | b | Yes or no\n\n{}", table(90, "b  "));
    check_marked(&table(70, "b"), &new, "attached");

    let old = "| K | V | N |\n| - | - | - |\n| a | [[Yes]] | x |\n";
    let new = "| K   | V   | N   |\n| --- | --- | --- |\n| a   | [[Yes]] | x   |\n";
    check_marked(old, &format!("One: Yes | x |\n\n{new}"), "attached");

    let table = |b: &str, v: &str| {
        let rows = format!("| {} | 7 | x |\n", "c".repeat(60));
        format!("| K | V | N |\n| - | - | - |\n{rows}| [[{b} | {v}]] | x |\n")
    };
    let new = format!("One: b | 210 | x |\n\n{}", table("b  ", "10"));
    check_marked(&table("b", "10"), &new, "attached");
    let new = format!("One: ab | 10 | x |\n\n{}", table("b  ", "10"));
    check_marked(&table("b", "10"), &new, "attached");
}

/// What is stored can begin within a cell, with text that would be a list marker on a line of
/// its own.
#[test]
fn context_begins_with_a_number_in_a_cell() {
    let table = |n: u32, k: &str| {
        let steps = "s".repeat(64 - "1.  |\n| k | ".len());
        let rows = format!("| Step {n}. {steps} |\n| {k} | [[Yes]] |\n| z | No |\n");
        format!("| Steps | V |\n| --- | --- |\n{rows}")
    };
    let new = |n, k| format!("New.\n\n{}", table(n, k));
    check_marked(&table(1, "k"), &new(1, "l"), "attached");
    check_marked(&table(1, "k"), &new(2, "l"), "stale");
}

/// The first cell of a table without outer pipes can become longer at its start.
#[test]
fn first_cell_of_the_table_is_another_word() {
    let old = "Task | Done\n--- | ---\nx | [[Yes]]\nb | No\n";
    let new = "MyTask | Done\n--- | ---\ny | [[Yes]]\nb | No\n";
    check_marked(old, new, "stale");
}

/// A comment on several rows, or on all of a table, follows them whatever the width of the
/// columns. A suggestion only does if nothing but the number of spaces changes in its text.
#[test]
fn anchors_with_the_delimiter_row_or_without_padding() {
    let table = "| Task | Done |\n| --- | --- |\n| a | Yes |";
    let padded = "| Task | Done |\n| ---- | ---- |\n| a    | Yes  |";
    let end = "\n| b | No |\n\nEnd.\n";
    let tight = "|a|Yes|";
    let start = "| Task | Done |\n| --- | --- |\n";
    for (old, new) in [
        (
            format!("[[{table}]]{end}"),
            format!("New.\n\n[[{padded}]]{end}"),
        ),
        (
            format!("{start}[[{tight}]]{end}"),
            format!("{start}[[| a | Yes |]]{end}"),
        ),
    ] {
        let ((old, from), (new, to)) = (marked(&old), marked(&new));
        let anchor = build_anchor(&old, "rev1", from.start, from.end);
        let comment = json!({ "id": "c", "type": "comment", "status": "active", "anchor": anchor });
        let after = anchor_of(&commit(&comment, &new, "rev2"));
        assert_eq!(after.start..after.end, to);
        let suggestion =
            json!({ "id": "s", "type": "suggestion", "status": "pending", "anchor": anchor });
        let after = commit(&suggestion, &new, "rev2");
        assert_eq!(after["anchor_state"], "stale");
    }
}

/// Only 64 characters are stored on each side. Wherever that cuts off a row, an anchor
/// keeps its cell if the width of the columns changes, or rows that aren't next to it, also
/// with the context that it gets from re-anchoring.
#[test]
fn context_can_end_anywhere_in_a_table() {
    for len in 1..70 {
        let mut table = Table::parse(&[
            "Task | Notes | Done | Live",
            "- | b | Yes | -",
            "c | d | Yes | No",
            "e | f | Yes | No",
            "g | h | Yes | -",
            "k | l | Yes | No",
        ]);
        table.after = "\n## After\n".to_string();
        *table.cell(2, 1) = "x".repeat(len);
        let mut texts = vec![table.render()];
        table.before = "# Before\n\nText.\n\n".to_string();
        texts.push(table.render());
        table.insert_row(1, cells("new | i | Yes | No"));
        texts.push(table.render());
        table.padded = true;
        texts.push(table.render());
        table.insert_row(7, cells("last | j | Yes | No"));
        texts.push(table.render());
        let quoted = texts.iter().map(Rendered::quoted).collect();

        let columns = [0, 1, 2, 3];
        let cells = (1..5).flat_map(|row| columns.map(|col| Target::Cell(row, col)));
        let lines = (0..5).flat_map(|row| [Target::Line(row), Target::Selection(row)]);
        let headers = columns.map(|col| Target::Cell(HEADER, col));
        let targets: Vec<Target> = cells.chain(lines).chain(headers).collect();
        for texts in [texts, quoted] {
            for &target in &targets {
                for mut record in records(&texts[0], target) {
                    for (i, new) in texts.iter().enumerate().skip(1) {
                        record = commit(&record, &new.text, &format!("rev{}", i + 1));
                        let outcome = outcome(&record, new, target);
                        assert_eq!(outcome, Right, "{target:?}, {len}, {i}:\n{}", new.text);
                    }
                }
                // And with the context that it gets when it is made.
                for new in &texts[1..] {
                    let outcomes = reanchor_rendered(&texts[0], new, target);
                    assert_eq!(outcomes, [Right; 2], "{target:?}, {len}:\n{}", new.text);
                }
            }
        }
    }
}

/// If a wide column is before the cell, all that is stored there can be padding. Then a
/// change after the cell leaves nothing that tells it from the same value in another row.
#[test]
fn only_padding_is_stored_before_the_cell() {
    let long = "x".repeat(70);
    let rows = [
        "Task | Notes | Done".to_string(),
        format!("a | {long} | No"),
        "b | short | Yes".to_string(),
        "c | short | No".to_string(),
    ];
    let rows: Vec<&str> = rows.iter().map(|row| row.as_str()).collect();
    let mut old = Table::parse(&rows);
    old.padded = true;
    let target = Target::Cell(2, 2);

    let mut new = old.clone();
    new.insert_row(3, cells("d | short | No"));
    assert_eq!(reanchor_both(&old, &new, target), [Stale; 2]);
    // As long as nothing around it changes, it stays.
    let mut new = old.clone();
    new.insert_row(4, cells("d | short | No"));
    assert_eq!(reanchor_both(&old, &new, target), [Right; 2]);
}

/// What is stored can end in the padding of a cell. The text of the cell ended there, so
/// one that is longer isn't the same.
#[test]
fn context_ends_in_the_padding_of_a_cell() {
    let long = "x".repeat(70);
    for (rows, col) in [
        (
            [
                "Task | Done | Cost | Notes",
                "a | Yes | 100 |",
                "b | Yes | 10 |",
            ],
            1,
        ),
        (
            [
                "Notes | Cost | Done | Task",
                " | 100 | Yes | a",
                " | 10 | Yes | b",
            ],
            2,
        ),
    ] {
        let mut old = Table::parse(&rows);
        old.padded = true;
        // This makes the other columns wide.
        let mut wide = vec![long.clone(); 4];
        wide[col] = "No".to_string();
        old.insert_row(3, wide);
        let mut new = old.clone();
        new.remove_row(2);
        let outcomes = reanchor_both(&old, &new, Target::Cell(2, col));
        assert_eq!(outcomes, STALE, "{}", new.render().text);
    }
}

/// A cell between two long ones: all that is stored is in its own row. If that is still
/// next to it on one side, the other side can change.
#[test]
fn a_cell_between_long_ones_when_one_of_them_is_edited() {
    let long = "a long note that goes on for more than sixty-four characters, so nothing else";
    let edit = |col: usize| move |t: &mut Table| *t.cell(2, col) = "new".to_string();
    let rows = |after: &str| {
        [
            "Before | Done | After".to_string(),
            format!("{long} 1 | Yes | {long}"),
            format!("{long} 2 | Yes | {after}{long}"),
        ]
    };
    let different = rows("different: ");
    let different = different.each_ref().map(|row| row.as_str());
    for col in [0, 2] {
        check_small(&different, edit(col), Target::Cell(2, 1), [Right; 2]);
    }
    // The row above now has as much of what was around it: only the distance differs, and
    // that depends on how long the rows are.
    let same = rows("");
    let same = same.each_ref().map(|row| row.as_str());
    check_small(&same, edit(0), Target::Cell(2, 1), [Stale; 2]);
}

/// The same with cells that are short, but in columns that are wide.
#[test]
fn a_cell_between_wide_columns_when_they_get_narrower() {
    let long = "a long note that goes on for more than sixty-four characters, so nothing else";
    let rows = [
        "Note | Ready | Comment".to_string(),
        format!("{long} | No | none"),
        "cache | Yes | none".to_string(),
        format!("proxy | No | {long}"),
        "queue | Yes | none".to_string(),
        "search | Yes | none".to_string(),
    ];
    let mut old = Table::parse(&rows.each_ref().map(|row| row.as_str()));
    old.padded = true;
    let mut new = old.clone();
    *new.cell(3, 2) = "short".to_string();
    let [comment, suggestion] = reanchor_both(&old, &new, Target::Cell(2, 1));
    assert!(matches!(comment, Stale | StaleElsewhere), "{comment:?}");
    assert_eq!(suggestion, Stale);
}

/// Of the next row, only the `|` that it begins with is stored. All rows have that.
#[test]
fn only_a_pipe_of_the_next_row_is_stored() {
    for len in 45..64 {
        let note = "x".repeat(len);
        let rows = [
            "Team | Note".to_string(),
            format!("red | {note}"),
            "red | not reviewed".to_string(),
            "blue | z".to_string(),
        ];
        let rows = rows.each_ref().map(|row| row.as_str());
        check_small(&rows, |t| t.remove_row(1), Target::Cell(1, 0), STALE);
    }
}

/// Many tables have the same header, so in the only row of one, nothing but the other cells
/// tells which table it is.
#[test]
fn only_row_of_a_table_when_another_table_has_the_same_header() {
    let header = "| Field | Type | Required |\n| --- | --- | --- |\n";
    let other = format!("## Create\n\n{header}| name | string | yes |\n");
    let other_marked = other.replace("yes", "[[yes]]");
    let old = format!("## Delete\n\n{header}| id | string | [[yes]] |\n\n{other}");
    let edited = format!("## Delete\n\n{header}| id | string | no |\n\n{other_marked}");
    check_marked(&old, &edited, "stale");
    check_marked(&old, &other_marked, "stale");
    // As long as the other cells are the same, the table can move or get more rows.
    check_marked(&old, &format!("New.\n\n{old}"), "attached");
    let row_added = old.replace("| id |", "| key | string | yes |\n| id |");
    check_marked(&old, &row_added, "attached");
}

/// If the header row is anchored as a whole, a new cell in it is a change of that row.
#[test]
fn whole_header_when_a_column_is_added() {
    let header = Target::Selection(HEADER);
    let rows = &["Task | Done", "a | Yes"];
    let after = |t: &mut Table| t.insert_row(2, cells("b | No"));
    check_small(rows, after, header, [Right; 2]);
    let column = |t: &mut Table| t.insert_col(0, cells("No | 1"));
    check_small(rows, column, header, [Stale; 2]);
}

/// Text directly after a table in a block quote isn't part of the table.
#[test]
fn text_directly_after_a_quoted_table() {
    let table = "> | Task | Done |\n> | --- | --- |\n> | a | Yes |\n";
    let old = format!("{table}> | b | [[Yes]] |\nText right after it.\n");
    check_marked(&old, &old.replace("| b |", "| c |"), "attached");
}

// ---------------------------------------------------------------------------
// Counts on random tables
// ---------------------------------------------------------------------------

/// Names for the column with ID 0, usually the first, where no two rows are the same.
const KEYS: &[&str] = &[
    "auth", "billing", "search", "export", "import", "audit", "mailer", "queue", "cache", "proxy",
    "backup", "metrics", "login", "invoices", "uploads", "reports", "webhooks", "café", "sync",
    "archive",
];

/// The other columns: a header, and values of which most occur in several rows.
const COLUMNS: &[(&str, &[&str])] = &[
    ("Ready", &["Yes", "No"]),
    ("Public", &["Yes", "No", "n/a"]),
    ("Limit", &["10", "20", "50", "100", "n/a"]),
    ("Days", &["1", "5", "10", "30"]),
    ("Status", &["open", "done", "in progress"]),
    (
        "Owner",
        &[
            "Ana", "Ben", "Cho", "Dee", "Eli", "Fay", "Zoë", "Ola", "Ravi", "Uma",
        ],
    ),
    (
        "Notes",
        &[
            "needs a review",
            "waits for legal",
            "runs every night",
            "see the runbook",
            "moved in May",
            "no known issues",
            "to be replaced",
            "only used in tests",
            "ask before restart",
            "owned by two teams",
        ],
    ),
];

/// A random table, and what is needed to make more rows and columns for it.
struct Sample {
    table: Table,
    /// The index in [`COLUMNS`] by column ID, from ID 1 on.
    kinds: Vec<usize>,
    unused_kinds: Vec<usize>,
    unused_keys: Vec<&'static str>,
}

impl Sample {
    fn new(rng: &mut Rng) -> Sample {
        let mut unused_kinds: Vec<usize> = (0..COLUMNS.len()).collect();
        let mut unused_keys = KEYS.to_vec();
        rng.shuffle(&mut unused_kinds);
        rng.shuffle(&mut unused_keys);
        let kinds = unused_kinds.split_off(COLUMNS.len() - rng.pick(2..6));
        let paragraph = "Some text that is next to the table, but not part of it.\n";
        let mut sample = Sample {
            table: Table {
                before: format!(
                    "# Title\n\n{}",
                    format!("{paragraph}\n").repeat(rng.pick(0..4))
                ),
                after: format!("\n{paragraph}").repeat(rng.pick(0..4)),
                cols: (0..=kinds.len()).collect(),
                rows: Vec::new(),
                padded: rng.pick(0..2) == 1,
            },
            kinds,
            unused_kinds,
            unused_keys,
        };
        let mut header = vec!["Service".to_string()];
        header.extend(sample.kinds.iter().map(|&kind| COLUMNS[kind].0.to_string()));
        sample.table.rows.push(Row {
            id: HEADER,
            cells: header,
        });
        for id in 1..rng.pick(4..13) {
            let cells = sample.new_row(rng);
            sample.table.rows.push(Row { id, cells });
        }
        // Then the first column can have the same value in several rows.
        if rng.pick(0..3) == 0 {
            sample
                .table
                .move_col(0, rng.pick(1..sample.table.cols.len()));
        }
        sample
    }

    fn new_row(&mut self, rng: &mut Rng) -> Vec<String> {
        let key = self.unused_keys.pop().unwrap();
        let cols = self.table.cols.iter();
        cols.map(|&col| match col {
            0 => key.to_string(),
            _ => rng.of(COLUMNS[self.kinds[col - 1]].1).unwrap().to_string(),
        })
        .collect()
    }

    /// Another value for a cell of column `col`.
    fn other_value(&mut self, col: usize, old: &str, rng: &mut Rng) -> String {
        if col == 0 {
            return self.unused_keys.pop().unwrap().to_string();
        }
        let values = COLUMNS[self.kinds[col - 1]].1.iter().copied();
        let others: Vec<&str> = values.filter(|&value| value != old).collect();
        rng.of(&others).unwrap().to_string()
    }

    /// Change the cell at `row` and `col`, by ID.
    fn edit_cell(&mut self, table: &mut Table, row: usize, col: usize, rng: &mut Rng) {
        let cell = table.cell(row, col);
        *cell = if row == HEADER {
            format!("New {}", cell.to_lowercase())
        } else {
            self.other_value(col, cell, rng)
        };
    }
}

/// What a random anchor is on.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Repeated,
    Once,
    Line,
    Selection,
    Header,
    HeaderSelection,
}

const KINDS: [Kind; 6] = [
    Kind::Repeated,
    Kind::Once,
    Kind::Line,
    Kind::Selection,
    Kind::Header,
    Kind::HeaderSelection,
];

impl Kind {
    fn pick(self, table: &Table, rng: &mut Rng) -> Option<Target> {
        let row = rng.pick(1..table.rows.len());
        let count = |cell: &String| {
            let all = table.rows.iter().flat_map(|row| &row.cells);
            all.filter(|other| *other == cell).count()
        };
        let cells = |wanted: fn(usize) -> bool| -> Vec<Target> {
            let body = table.rows[1..].iter();
            body.flat_map(|row| {
                row.cells
                    .iter()
                    .zip(&table.cols)
                    .map(move |cell| (row.id, cell))
            })
            .filter(|(_, (cell, _))| wanted(count(cell)))
            .map(|(row, (_, &col))| Target::Cell(row, col))
            .collect()
        };
        match self {
            Kind::Repeated => rng.of(&cells(|count| count > 1)),
            Kind::Once => rng.of(&cells(|count| count == 1)),
            Kind::Line => Some(Target::Line(row)),
            Kind::Selection => Some(Target::Selection(row)),
            Kind::Header => Some(Target::Cell(HEADER, rng.pick(0..table.cols.len()))),
            Kind::HeaderSelection => Some(Target::HeaderSelection(rng.pick(0..table.cols.len()))),
        }
    }
}

/// Makes the edited table, or `None` if the edit doesn't apply to the target. It may
/// change `sample.table`, the old one, first.
type Edit = fn(&mut Sample, Target, &mut Rng) -> Option<Table>;

/// Insert a row at one of the places `at` gives for the index of the anchored row
/// and the number of rows.
fn insert_at(
    sample: &mut Sample,
    target: Target,
    rng: &mut Rng,
    at: fn(usize, usize) -> Range<usize>,
) -> Option<Table> {
    let mut new = sample.table.clone();
    let places = at(new.row_index(target.row()), new.rows.len());
    // Nothing goes above the header.
    let places = places.start.max(1)..places.end;
    if places.is_empty() {
        return None;
    }
    let row = sample.new_row(rng);
    new.insert_row(rng.pick(places), row);
    Some(new)
}

/// Remove one of the rows at the indexes that `of` gives, like [`insert_at`].
fn remove_from(
    sample: &Sample,
    target: Target,
    rng: &mut Rng,
    of: fn(usize, usize) -> Range<usize>,
) -> Option<Table> {
    let mut new = sample.table.clone();
    let rows = of(new.row_index(target.row()), new.rows.len());
    let rows = rows.start.max(1)..rows.end;
    if rows.is_empty() {
        return None;
    }
    new.rows.remove(rng.pick(rows));
    Some(new)
}

/// Copy the anchored row, in the old table, to a place next to it or to one that isn't.
/// Then remove the copy, or the anchored row itself.
fn remove_one_of_two(
    sample: &mut Sample,
    target: Target,
    rng: &mut Rng,
    is_adjacent: bool,
    removes_anchored: bool,
) -> Option<Table> {
    if target.row() == HEADER {
        return None;
    }
    let table = &mut sample.table;
    let copy = table.unused_row_id();
    let anchored = table.row_index(target.row());
    let places: Vec<usize> = (1..table.rows.len() + 1)
        .filter(|&at| (at == anchored || at == anchored + 1) == is_adjacent)
        .collect();
    let row = table.rows[anchored].cells.clone();
    table.insert_row(rng.of(&places)?, row);
    let mut new = table.clone();
    new.remove_row(if removes_anchored { target.row() } else { copy });
    Some(new)
}

const EDITS: &[(&str, Edit)] = &[
    ("Row inserted further above", |s, t, rng| {
        insert_at(s, t, rng, |row, _| 1..row)
    }),
    ("Row inserted directly above", |s, t, rng| {
        insert_at(s, t, rng, |row, _| row..row + 1)
    }),
    ("Row inserted directly below", |s, t, rng| {
        insert_at(s, t, rng, |row, _| row + 1..row + 2)
    }),
    ("Row inserted further below", |s, t, rng| {
        insert_at(s, t, rng, |row, rows| row + 2..rows + 1)
    }),
    ("Another row above removed", |s, t, rng| {
        remove_from(s, t, rng, |row, _| 1..row)
    }),
    ("Another row below removed", |s, t, rng| {
        remove_from(s, t, rng, |row, rows| row + 1..rows)
    }),
    ("Anchored row removed", |s, t, rng| {
        remove_from(s, t, rng, |row, _| row..row + 1)
    }),
    ("Rows sorted by a column", |s, t, rng| {
        if t.row() == HEADER {
            return None;
        }
        let mut new = s.table.clone();
        new.sort_by(rng.of(&new.cols)?);
        Some(new)
    }),
    ("Rows shuffled", |s, t, rng| {
        if t.row() == HEADER {
            return None;
        }
        let mut new = s.table.clone();
        rng.shuffle(&mut new.rows[1..]);
        Some(new)
    }),
    ("Anchored row moved", |s, t, rng| {
        if t.row() == HEADER {
            return None;
        }
        let mut new = s.table.clone();
        let row = new.rows.remove(new.row_index(t.row()));
        new.rows.insert(rng.pick(1..new.rows.len() + 1), row);
        Some(new)
    }),
    ("Column added", |s, _, rng| {
        let mut new = s.table.clone();
        let (header, values) = COLUMNS[*s.unused_kinds.first()?];
        let mut col = vec![header.to_string()];
        col.extend(
            new.rows[1..]
                .iter()
                .map(|_| rng.of(values).unwrap().to_string()),
        );
        new.insert_col(rng.pick(0..new.cols.len() + 1), col);
        Some(new)
    }),
    ("Another column removed", |s, t, rng| {
        let mut new = s.table.clone();
        new.remove_col(rng.of(&new.other_cols(t))?);
        Some(new)
    }),
    ("Anchored column removed", |s, t, _| {
        let (_, col) = t.cell()?;
        let mut new = s.table.clone();
        new.remove_col(col);
        Some(new)
    }),
    ("Column moved", |s, _, rng| {
        let mut new = s.table.clone();
        let col = rng.of(&new.cols)?;
        new.move_col(col, rng.pick(0..new.cols.len()));
        Some(new)
    }),
    ("Column widths changed", |s, _, _| {
        let mut new = s.table.clone();
        new.padded = !new.padded;
        Some(new)
    }),
    ("Another cell of the row edited", |s, t, rng| {
        let mut new = s.table.clone();
        let col = rng.of(&new.other_cols(t))?;
        s.edit_cell(&mut new, t.row(), col, rng);
        Some(new)
    }),
    ("Anchored cell edited", |s, t, rng| {
        let (row, col) = t.cell()?;
        let mut new = s.table.clone();
        s.edit_cell(&mut new, row, col, rng);
        Some(new)
    }),
    (
        "Two identical rows apart, other one removed",
        |s, t, rng| remove_one_of_two(s, t, rng, false, false),
    ),
    (
        "Two identical rows apart, anchored one removed",
        |s, t, rng| remove_one_of_two(s, t, rng, false, true),
    ),
    // The text is the same whichever is removed, so no algorithm can be right for both.
    (
        "Two adjacent identical rows, other one removed",
        |s, t, rng| remove_one_of_two(s, t, rng, true, false),
    ),
    (
        "Two adjacent identical rows, anchored one removed",
        |s, t, rng| remove_one_of_two(s, t, rng, true, true),
    ),
];

/// Tables for each edit and [`Kind`] that it applies to.
const TABLES: usize = 100;

/// The smallest old and new table, and target, for which a record is on a wrong cell, and
/// the index in [`records`] of that record: the comment, if both are.
type Example = (Table, Table, Target, usize);

/// Where in the old table an anchor is that ends up on a wrong cell: the first of these
/// that applies.
const PLACES: [&str; 5] = [
    "last cell of the table",
    "last row",
    "first column",
    "last column",
    "elsewhere",
];

/// The index in [`PLACES`] of `target`. Whole rows are only in the last row or elsewhere.
fn place(table: &Table, target: Target) -> usize {
    let in_last_row = table.row_index(target.row()) + 1 == table.rows.len();
    let col = target.cell().map(|(_, col)| table.col_index(col));
    let in_last_col = col.is_some_and(|col| col + 1 == table.cols.len());
    let applies = [
        in_last_row && in_last_col,
        in_last_row,
        col == Some(0),
        in_last_col,
        true,
    ];
    applies.iter().position(|&applies| applies).unwrap()
}

/// How often each outcome occurs for `edit`, by kind of anchor.
struct Counts {
    comments: Vec<(Kind, Vec<Outcome>)>,
    suggestions: Vec<(Kind, Vec<Outcome>)>,
    /// The comments on a wrong cell, by [`PLACES`].
    wrong_places: [usize; PLACES.len()],
    example: Option<Example>,
}

fn count(name: &str, edit: Edit) -> Counts {
    let mut rng = Rng::new(name);
    let mut counts = Counts {
        comments: Vec::new(),
        suggestions: Vec::new(),
        wrong_places: [0; PLACES.len()],
        example: None,
    };
    let size = |(old, new, ..): &Example| old.render().text.len() + new.render().text.len();
    for kind in KINDS {
        let (mut comments, mut suggestions) = (Vec::new(), Vec::new());
        // Some edits don't apply to every table, or change nothing in it.
        for _ in 0..TABLES * 10 {
            if comments.len() == TABLES {
                break;
            }
            let mut sample = Sample::new(&mut rng);
            let Some(target) = kind.pick(&sample.table, &mut rng) else {
                continue;
            };
            let Some(new) = edit(&mut sample, target, &mut rng) else {
                continue;
            };
            let old = sample.table;
            if new.render().text == old.render().text {
                continue;
            }
            let [comment, suggestion] = reanchor_both(&old, &new, target);
            comments.push(comment);
            suggestions.push(suggestion);
            if comment == Wrong {
                counts.wrong_places[place(&old, target)] += 1;
            }
            let wrong = [comment, suggestion].iter().position(|&o| o == Wrong);
            if let Some(record) = wrong {
                let example = (old, new, target, record);
                if counts
                    .example
                    .as_ref()
                    .is_none_or(|e| size(&example) < size(e))
                {
                    counts.example = Some(example);
                }
            }
        }
        if !comments.is_empty() {
            assert_eq!(comments.len(), TABLES, "{name}, {kind:?}: too few tables");
            counts.comments.push((kind, comments));
            counts.suggestions.push((kind, suggestions));
        }
    }
    counts
}

fn describe((old, new, target, record): &Example) -> String {
    let (old, new) = (old.render(), new.render());
    let record = &records(&old, *target)[*record];
    let (was, now) = (
        anchor_of(record),
        anchor_of(&commit(record, &new.text, "rev2")),
    );
    let mark = |text: &str, at: &Anchor| -> String {
        let chars: Vec<char> = text.chars().collect();
        let part = |range: Range<usize>| chars[range].iter().collect::<String>();
        let (before, after) = (part(0..at.start), part(at.end..chars.len()));
        format!("{before}[[{}]]{after}", part(at.start..at.end))
    };
    format!(
        "A {} on {target:?}\n{}\n=>\n\n{}",
        record["type"].as_str().unwrap(),
        mark(&old.text, &was),
        mark(&new.text, &now)
    )
}

/// Edit | anchors | comments: right, stale on the target, stale elsewhere, orphaned,
/// **wrong** | suggestions: right, stale, orphaned, **wrong**.
///
/// If the anchored text was removed or replaced, "right" can't occur, and stale or
/// orphaned is the best outcome.
const OUTCOMES: &str = "\
| Row inserted further above | 400 | 400 | 0 | 0 | 0 | 0 | 400 | 0 | 0 | 0 |
| Row inserted directly above | 400 | 400 | 0 | 0 | 0 | 0 | 400 | 0 | 0 | 0 |
| Row inserted directly below | 600 | 600 | 0 | 0 | 0 | 0 | 600 | 0 | 0 | 0 |
| Row inserted further below | 600 | 600 | 0 | 0 | 0 | 0 | 600 | 0 | 0 | 0 |
| Another row above removed | 400 | 400 | 0 | 0 | 0 | 0 | 400 | 0 | 0 | 0 |
| Another row below removed | 600 | 600 | 0 | 0 | 0 | 0 | 600 | 0 | 0 | 0 |
| Anchored row removed | 400 | 0 | 0 | 103 | 296 | 1 | 0 | 103 | 296 | 1 |
| Rows sorted by a column | 400 | 123 | 249 | 15 | 13 | 0 | 123 | 264 | 13 | 0 |
| Rows shuffled | 400 | 71 | 279 | 22 | 27 | 1 | 71 | 301 | 27 | 1 |
| Anchored row moved | 400 | 7 | 321 | 39 | 31 | 2 | 7 | 360 | 31 | 2 |
| Column added | 600 | 155 | 415 | 1 | 29 | 0 | 155 | 416 | 29 | 0 |
| Another column removed | 600 | 127 | 345 | 3 | 125 | 0 | 127 | 348 | 125 | 0 |
| Anchored column removed | 400 | 0 | 0 | 7 | 393 | 0 | 0 | 7 | 393 | 0 |
| Column moved | 600 | 50 | 407 | 1 | 141 | 1 | 50 | 408 | 141 | 1 |
| Column widths changed | 600 | 600 | 0 | 0 | 0 | 0 | 600 | 0 | 0 | 0 |
| Another cell of the row edited | 600 | 469 | 91 | 6 | 34 | 0 | 388 | 178 | 34 | 0 |
| Anchored cell edited | 400 | 0 | 116 | 60 | 224 | 0 | 0 | 176 | 224 | 0 |
| Two identical rows apart, other one removed | 400 | 400 | 0 | 0 | 0 | 0 | 400 | 0 | 0 | 0 |
| Two identical rows apart, anchored one removed | 400 | 0 | 0 | 365 | 30 | 5 | 0 | 365 | 30 | 5 |
| Two adjacent identical rows, other one removed | 400 | 400 | 0 | 0 | 0 | 0 | 400 | 0 | 0 | 0 |
| Two adjacent identical rows, anchored one removed | 400 | 0 | 0 | 0 | 0 | 400 | 0 | 0 | 0 | 400 |
";

/// Edit | comments for each of [`KINDS`], 100 in all: right/stale on the target/stale
/// elsewhere/orphaned/**wrong**. `-` is where the edit doesn't apply.
///
/// If another cell of the row is edited, or a column changes, that also changes the text
/// of an anchor on the whole row, but not that of an anchor on a cell, apart from the
/// spaces in [`Kind::HeaderSelection`]. With two identical rows, a value that occurred
/// once occurs twice.
const BY_KIND: &str = "\
| Row inserted further above | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | - | - |
| Row inserted directly above | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | - | - |
| Row inserted directly below | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 |
| Row inserted further below | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 |
| Another row above removed | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | - | - |
| Another row below removed | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 |
| Anchored row removed | 0/0/69/30/1 | 0/0/6/94/0 | 0/0/18/82/0 | 0/0/10/90/0 | - | - |
| Rows sorted by a column | 43/29/15/13/0 | 30/70/0/0/0 | 23/77/0/0/0 | 27/73/0/0/0 | - | - |
| Rows shuffled | 18/34/21/26/1 | 21/77/1/1/0 | 16/84/0/0/0 | 16/84/0/0/0 | - | - |
| Anchored row moved | 2/27/38/31/2 | 5/94/1/0/0 | 0/100/0/0/0 | 0/100/0/0/0 | - | - |
| Column added | 5/80/0/15/0 | 9/91/0/0/0 | 0/98/1/1/0 | 0/87/0/13/0 | 68/32/0/0/0 | 73/27/0/0/0 |
| Another column removed | 3/51/2/44/0 | 3/97/0/0/0 | 0/65/0/35/0 | 0/53/1/46/0 | 58/42/0/0/0 | 63/37/0/0/0 |
| Anchored column removed | 0/0/7/93/0 | 0/0/0/100/0 | - | - | 0/0/0/100/0 | 0/0/0/100/0 |
| Column moved | 0/63/1/35/1 | 1/99/0/0/0 | 0/51/0/49/0 | 0/43/0/57/0 | 22/78/0/0/0 | 27/73/0/0/0 |
| Column widths changed | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 |
| Another cell of the row edited | 97/3/0/0/0 | 96/4/0/0/0 | 50/30/4/16/0 | 31/49/2/18/0 | 98/2/0/0/0 | 97/3/0/0/0 |
| Anchored cell edited | 0/5/57/38/0 | 0/0/3/97/0 | - | - | 0/91/0/9/0 | 0/20/0/80/0 |
| Two identical rows apart, other one removed | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | - | - |
| Two identical rows apart, anchored one removed | 0/0/68/30/2 | 0/0/97/0/3 | 0/0/100/0/0 | 0/0/100/0/0 | - | - |
| Two adjacent identical rows, other one removed | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | 100/0/0/0/0 | - | - |
| Two adjacent identical rows, anchored one removed | 0/0/0/0/100 | 0/0/0/0/100 | 0/0/0/0/100 | 0/0/0/0/100 | - | - |
";

/// The comments on a wrong cell by [`PLACES`], without the edits of identical rows.
const WRONG_BY_PLACE: &str = "\
| last cell of the table | 1 |
| last row | 1 |
| first column | 1 |
| last column | 0 |
| elsewhere | 2 |
";

#[test]
fn counts_on_random_tables() {
    let n = |outcomes: &[(Kind, Vec<Outcome>)], wanted: Outcome| {
        let all = outcomes.iter().flat_map(|(_, outcomes)| outcomes);
        all.filter(|&&outcome| outcome == wanted).count()
    };
    let mut all = String::new();
    let mut by_kind = String::new();
    let counted: Vec<Counts> = std::thread::scope(|scope| {
        let threads: Vec<_> = EDITS
            .iter()
            .map(|&(name, edit)| scope.spawn(move || count(name, edit)))
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    for (&(name, _), counts) in EDITS.iter().zip(&counted) {
        let (c, s) = (&counts.comments, &counts.suggestions);
        writeln!(
            all,
            "| {name} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            c.len() * TABLES,
            n(c, Right),
            n(c, Stale),
            n(c, StaleElsewhere),
            n(c, Orphaned),
            n(c, Wrong),
            n(s, Right),
            n(s, Stale),
            n(s, Orphaned),
            n(s, Wrong),
        )
        .unwrap();
        write!(by_kind, "| {name} |").unwrap();
        for kind in KINDS {
            let of_kind: Vec<_> = c.iter().filter(|(k, _)| *k == kind).cloned().collect();
            let counts = [Right, Stale, StaleElsewhere, Orphaned, Wrong]
                .map(|outcome| n(&of_kind, outcome).to_string())
                .join("/");
            let counts = if of_kind.is_empty() { "-" } else { &counts };
            write!(by_kind, " {counts} |").unwrap();
        }
        by_kind.push('\n');
        if let Some(example) = &counts.example {
            println!(
                "## {name}: the smallest wrong example\n\n{}\n",
                describe(example)
            );
        }
    }
    let mut by_place = String::new();
    for (i, place) in PLACES.iter().enumerate() {
        let edits = EDITS.iter().zip(&counted);
        let wrong: usize = edits
            .filter(|((name, _), _)| !name.contains("identical rows"))
            .map(|(_, counts)| counts.wrong_places[i])
            .sum();
        writeln!(by_place, "| {place} | {wrong} |").unwrap();
    }
    println!("{all}\n{by_kind}\n{by_place}");
    assert_eq!(all, OUTCOMES, "the outcomes changed:\n{all}");
    assert_eq!(by_kind, BY_KIND, "the outcomes by kind changed:\n{by_kind}");
    assert_eq!(by_place, WRONG_BY_PLACE, "the places changed:\n{by_place}");
}

// ---------------------------------------------------------------------------
// Counts over several commits
// ---------------------------------------------------------------------------

/// Edit a cell in one of the rows at the indexes `rows`, but not the anchored one.
fn edit_other_cell(
    sample: &mut Sample,
    table: &mut Table,
    rows: Range<usize>,
    target: Target,
    rng: &mut Rng,
) {
    let cells: Vec<(usize, usize)> = table.rows[rows]
        .iter()
        .flat_map(|row| table.cols.iter().map(|&col| (row.id, col)))
        .filter(|&cell| target.cell() != Some(cell))
        .collect();
    let (row, col) = rng.of(&cells).unwrap();
    sample.edit_cell(table, row, col, rng);
}

/// Something that removes the text a comment is on.
type Remove = fn(&mut Sample, &mut Table, Target, &mut Rng);

const ROW_REMOVED: Remove = |_, table, target, _| table.remove_row(target.row());
const CELL_EDITED: Remove = |sample, table, target, rng| {
    let (row, col) = target.cell().unwrap();
    sample.edit_cell(table, row, col, rng);
};

/// Commits that each edit another cell than a commented one: any, or one that is in its row
/// or next to that. If there is a [`Remove`], one of the commits does that instead.
const COURSES: &[(&str, bool, Option<Remove>)] = &[
    ("Any other cells edited", false, None),
    ("Cells nearby edited", true, None),
    ("… and the anchored row removed", true, Some(ROW_REMOVED)),
    ("… and the anchored cell edited", true, Some(CELL_EDITED)),
];

fn follow_comments(name: &str, is_near: bool, remove: Option<Remove>) -> Course {
    let mut rng = Rng::new(name);
    let mut course = Course::default();
    while course.comments() < FOLLOWED {
        let mut sample = Sample::new(&mut rng);
        let kind = [Kind::Repeated, Kind::Once][course.comments() % 2];
        let Some(target) = kind.pick(&sample.table, &mut rng) else {
            continue;
        };
        let mut table = sample.table.clone();
        let at = table.row_index(target.row());
        let removal = remove.map(|remove| (removed_in(&mut rng), remove));
        let first = table.render();
        let mut spans = vec![first.span(target)];
        let mut texts = vec![first.text];
        for i in 0..COMMITS {
            match removal {
                Some((removed_in, remove)) if i == removed_in => {
                    remove(&mut sample, &mut table, target, &mut rng);
                }
                _ => {
                    let all = 1..table.rows.len();
                    let rows = if is_near {
                        // The row may be gone, and may have been the last one.
                        let at = at.min(all.end - 1);
                        (at - 1).max(all.start)..(at + 2).min(all.end)
                    } else {
                        all
                    };
                    edit_other_cell(&mut sample, &mut table, rows, target, &mut rng);
                }
            }
            let new = table.render();
            let is_there = removal.is_none_or(|(removed_in, _)| i < removed_in);
            spans.push(new.span(target).filter(|_| is_there));
            texts.push(new.text);
        }
        course.follow(&texts, &spans);
    }
    course
}

/// The columns are those of [`Course::row`].
///
/// The one comment that was flagged because edits added up is on the last row. Re-anchoring
/// had stored 64 characters after it, just up to the line break that ends the table, so what
/// was stored doesn't say that the table ends there. A new comment has none of that line break.
const OVER_COMMITS: &str = "\
| Any other cells edited | 1000 | 10 | 0 | 990 | 10 | 0 | 0 | 3315 | 990 |
| Cells nearby edited | 1000 | 22 | 1 | 979 | 21 | 0 | 0 | 5496 | 979 |
| … and the anchored row removed | 1000 | 15 | 0 | 0 | 361 | 639 | 0 | 3776 | 0 |
| … and the anchored cell edited | 1000 | 14 | 0 | 0 | 277 | 723 | 0 | 3773 | 0 |
";

#[test]
fn counts_over_several_commits() {
    let all: String = std::thread::scope(|scope| {
        let threads: Vec<_> = COURSES
            .iter()
            .map(|&(name, is_near, remove)| {
                scope.spawn(move || follow_comments(name, is_near, remove).row(name))
            })
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    println!("{all}");
    assert_eq!(all, OVER_COMMITS, "the outcomes changed:\n{all}");
}
