//! Construction of [`Anchor`]s per spec Sections 13.1 and 13.2.
//!
//! `reanchor.rs` *consumes* anchors and is already USV-correct; this module is
//! for *producing* them (e.g. from a browser selection), which requires the
//! same USV-offset and block-boundary rules on the write side.

use crate::objects::Anchor;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

const MAX_CONTEXT_LEN: usize = 64;

/// Build an anchor from Unicode scalar value (USV) offsets into `content`.
///
/// `start`/`end` are 0-indexed USV offsets per spec Section 13.1, with `end`
/// exclusive. `prefix`/`suffix` capture up to 64 USVs of context per Section
/// 13.2, clamped at the nearest CommonMark block boundary.
pub fn build_anchor(content: &str, rev: &str, start: usize, end: usize) -> Anchor {
    let chars: Vec<char> = content.chars().collect();
    let end = end.min(chars.len());
    let start = start.min(end);
    let exact: String = chars[start..end].iter().collect();

    let (prefix_floor, suffix_ceiling) = block_bounds(content, &chars, start, end);

    let prefix_start = prefix_floor.max(start.saturating_sub(MAX_CONTEXT_LEN));
    let prefix: String = chars[prefix_start..start].iter().collect();

    let suffix_end = suffix_ceiling.min(end + MAX_CONTEXT_LEN);
    let suffix: String = chars[end..suffix_end].iter().collect();

    Anchor {
        rev: rev.to_string(),
        start,
        end,
        exact,
        prefix,
        suffix,
    }
}

/// Build an anchor from UTF-16 code unit offsets (e.g. JavaScript string
/// indices, `Range` offsets, or unist `position.offset` values) into
/// `content`, converting to USV offsets internally so callers never have to
/// reason about the distinction.
pub fn build_anchor_from_utf16(content: &str, rev: &str, start16: u32, end16: u32) -> Anchor {
    let (start, end) = utf16_offsets_to_usv(content, start16, end16);
    build_anchor(content, rev, start, end)
}

/// Convert a pair of UTF-16 code unit offsets into `content` to USV (`char`)
/// offsets in a single pass over `content`.
fn utf16_offsets_to_usv(content: &str, start16: u32, end16: u32) -> (usize, usize) {
    let mut utf16_count = 0u32;
    let mut usv_count = 0usize;
    let mut start = None;
    let mut end = None;
    for ch in content.chars() {
        if start.is_none() && utf16_count >= start16 {
            start = Some(usv_count);
        }
        if end.is_none() && utf16_count >= end16 {
            end = Some(usv_count);
            break;
        }
        utf16_count += ch.len_utf16() as u32;
        usv_count += 1;
    }
    (start.unwrap_or(usv_count), end.unwrap_or(usv_count))
}

/// A block that [`block_bounds`] has seen the start of.
struct OpenBlock {
    /// Where its text starts, in bytes.
    start: usize,
    is_item: bool,
    /// It is a list item, and all that it has so far is text.
    is_text_item: bool,
}

impl OpenBlock {
    fn leaf(start: usize) -> Self {
        OpenBlock {
            start,
            is_item: false,
            is_text_item: false,
        }
    }
}

/// Compute the nearest block-boundary clamp for prefix/suffix capture around
/// the USV range `[start, end)`, per spec Section 13.2.
///
/// Returns `(prefix_floor, suffix_ceiling)`: the prefix must not start before
/// `prefix_floor`, and the suffix must not end past `suffix_ceiling`. If
/// `start`/`end` isn't in any tracked block, as before the marker of a list
/// item, the context on that side stops at the nearest block, and has no
/// whitespace next to that.
fn block_bounds(content: &str, chars: &[char], start: usize, end: usize) -> (usize, usize) {
    let doc_len = chars.len();
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_GFM);

    // Byte offset -> USV offset map. pulldown-cmark ranges are always at char
    // boundaries, so a direct lookup (rather than interpolation) is exact.
    // Capacity is by entry count (one per char boundary, i.e. `doc_len + 1`),
    // not byte length, which would over-allocate for multi-byte content.
    let mut byte_to_usv = std::collections::HashMap::with_capacity(doc_len + 1);
    let mut usv_idx = 0usize;
    for (byte_idx, _) in content.char_indices() {
        byte_to_usv.insert(byte_idx, usv_idx);
        usv_idx += 1;
    }
    byte_to_usv.insert(content.len(), usv_idx);

    let mut prefix_floor = 0usize;
    let mut suffix_ceiling = doc_len;
    let (mut start_in_block, mut end_in_block) = (false, false);
    // The nearest blocks before `start` and after `end`.
    let (mut block_before, mut block_after) = (0usize, doc_len);
    // Byte offset of each currently-open tracked block, innermost last. Since
    // `note_block` only ever tightens `prefix_floor`/`suffix_ceiling` (via
    // `max`/`min`), applying it for every tracked Start/End pair — regardless
    // of nesting depth — is order-independent: whichever pair is smallest
    // (tightest) around `start`/`end` wins, so no depth bookkeeping is needed.
    let mut open_blocks: Vec<OpenBlock> = Vec::new();

    let mut note_block = |block_start_byte: usize, mut block_end_byte: usize, is_leaf: bool| {
        // pulldown-cmark includes a paragraph's trailing blank-line newline in
        // its range; trim it so the boundary lands on the block's own text.
        while block_end_byte > block_start_byte && content.as_bytes()[block_end_byte - 1] == b'\n' {
            block_end_byte -= 1;
        }
        let block_start = byte_to_usv.get(&block_start_byte).copied().unwrap_or(0);
        let block_end = byte_to_usv.get(&block_end_byte).copied().unwrap_or(doc_len);
        if block_start <= start && start <= block_end {
            prefix_floor = prefix_floor.max(block_start);
            start_in_block |= is_leaf;
        } else if block_end < start {
            block_before = block_before.max(block_end);
        }
        if block_start <= end && end <= block_end {
            suffix_ceiling = suffix_ceiling.min(block_end);
            end_in_block |= is_leaf;
        } else if block_start > end {
            block_after = block_after.min(block_start);
        }
    };

    for (event, range) in Parser::new_ext(content, opts).into_offset_iter() {
        // The first block in an item ends the item's own text, which has no events
        // of its own in a tight list.
        if let Event::Start(tag) = &event {
            if let Some(item) = open_blocks.last_mut().filter(|open| open.is_text_item) {
                if is_tracked_block(tag) || matches!(tag, Tag::List(_) | Tag::BlockQuote(_)) {
                    item.is_text_item = false;
                    let line_start = content[..range.start].rfind('\n').map_or(0, |i| i + 1);
                    if item.start < line_start {
                        note_block(item.start, line_start, true);
                    }
                }
            }
        }
        match event {
            Event::Start(Tag::Item) => {
                // A tight list item's range starts at its own list marker
                // ("- ", "1. ", etc), but mdast's paragraph node for the same
                // item — which TS's `computeBlockBounds` uses — starts after
                // it. Strip the marker here so both implementations agree on
                // where the item's content (as opposed to its syntax) begins.
                open_blocks.push(OpenBlock {
                    start: strip_list_marker(content, range.start),
                    is_item: true,
                    is_text_item: true,
                });
            }
            Event::Start(Tag::CodeBlock(CodeBlockKind::Indented)) => {
                open_blocks.push(OpenBlock::leaf(indented_code_start(content, range.start)));
            }
            Event::Start(tag) if is_tracked_block(&tag) => {
                open_blocks.push(OpenBlock::leaf(range.start));
            }
            Event::End(tag_end) if is_tracked_block_end(&tag_end) => {
                if let Some(block) = open_blocks.pop() {
                    let is_leaf = !block.is_item || block.is_text_item;
                    note_block(block.start, range.end, is_leaf);
                }
            }
            Event::Rule => {
                note_block(range.start, range.end, true);
            }
            _ => {}
        }
    }

    let is_blank = |at: usize| chars[at].is_whitespace();
    if !start_in_block {
        let mut between = block_before..start;
        prefix_floor = prefix_floor.max(between.find(|&at| !is_blank(at)).unwrap_or(start));
    }
    if !end_in_block {
        let mut between = end..block_after;
        let last = between.rfind(|&at| !is_blank(at));
        suffix_ceiling = suffix_ceiling.min(last.map_or(end, |at| at + 1));
    }
    (prefix_floor, suffix_ceiling)
}

/// Where an indented code block starts, given the start of its pulldown-cmark
/// range. That range starts after the 4-space code indent; mdast's `code` node
/// starts before it, at the container's content offset. The indent is part of
/// the block's content, so step back over it (but not over container markers).
pub(crate) fn indented_code_start(content: &str, range_start: usize) -> usize {
    let bytes = content.as_bytes();
    let line_begin = content[..range_start].rfind('\n').map_or(0, |i| i + 1);
    let mut line_start = range_start;
    // Step back over up to 4 columns of space/tab indentation; a
    // tab spans to the next multiple-of-4 column of the line.
    // Columns are visual: expand tabs forward from the line start
    // (so earlier container tabs shift later tab stops).
    let mut col_before = Vec::new(); // visual column at each byte of the line
    let mut col = 0usize;
    for &b in &bytes[line_begin..range_start] {
        col_before.push(col);
        col = if b == b'\t' {
            col + 4 - col % 4
        } else {
            col + 1
        };
    }
    let target = col.saturating_sub(4);
    while line_start > line_begin
        && matches!(bytes[line_start - 1], b' ' | b'\t')
        && col_before[line_start - 1 - line_begin] >= target
    {
        line_start -= 1;
    }
    line_start
}

/// Return the byte offset just past a CommonMark list marker (bullet `-`/`+`/`*`
/// or ordered `<digits>.`/`<digits>)`), its up-to-3-space leading indentation,
/// its trailing whitespace, and (per GFM) a task-list checkbox (`[ ]`/`[x]`/`[X]`)
/// with its own trailing whitespace, starting at `start_byte`. Returns
/// `start_byte` unchanged if no marker is recognized there, so callers can use
/// the result unconditionally.
fn strip_list_marker(content: &str, start_byte: usize) -> usize {
    let bytes = content.as_bytes();
    let mut i = start_byte;

    // A top-level list item's pulldown-cmark range starts at its indentation
    // (if any), not at the marker itself; CommonMark allows up to 3 leading
    // spaces before a marker still counts as unindented.
    let mut indent = 0;
    while indent < 3 && bytes.get(i) == Some(&b' ') {
        i += 1;
        indent += 1;
    }

    if let Some(&b) = bytes.get(i) {
        if matches!(b, b'-' | b'+' | b'*') {
            i += 1;
        } else if b.is_ascii_digit() {
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
            match bytes.get(i) {
                Some(b'.') | Some(b')') => i += 1,
                _ => return start_byte,
            }
        } else {
            return start_byte;
        }
    } else {
        return start_byte;
    }

    let after_marker = i;
    i = skip_inline_whitespace(bytes, i);
    // Five or more spaces after the marker: CommonMark makes the item's
    // content start one space after the marker, with the rest being the
    // indent of an indented code block that begins on the item's first line.
    // Don't swallow that indent into the item floor.
    if i - after_marker > 4 && bytes[after_marker..i].iter().all(|&b| b == b' ') {
        return after_marker + 1;
    }
    // A marker must be followed by whitespace or end-of-line/document;
    // otherwise it isn't a list marker (e.g. "-foo").
    if i == after_marker && !matches!(bytes.get(i), None | Some(b'\n')) {
        return start_byte;
    }

    // GFM task-list checkbox: "[ ]", "[x]", or "[X]", followed by whitespace.
    if bytes.get(i) == Some(&b'[')
        && matches!(bytes.get(i + 1), Some(b' ') | Some(b'x') | Some(b'X'))
        && bytes.get(i + 2) == Some(&b']')
    {
        let after_checkbox = i + 3;
        let after_checkbox_ws = skip_inline_whitespace(bytes, after_checkbox);
        if after_checkbox_ws > after_checkbox
            || matches!(bytes.get(after_checkbox), None | Some(b'\n'))
        {
            i = after_checkbox_ws;
        }
    }

    i
}

fn skip_inline_whitespace(bytes: &[u8], mut i: usize) -> usize {
    while matches!(bytes.get(i), Some(b' ') | Some(b'\t')) {
        i += 1;
    }
    i
}

/// Whether `tag` opens a block-level construct tracked as a boundary per
/// CommonMark: paragraphs, headings, code blocks, HTML blocks, tables, and
/// list items. Other container blocks (block quotes, lists) aren't tracked
/// directly — the tracked blocks nested inside them already carry tighter
/// boundaries, which transitively respects those container boundaries too.
///
/// List items *are* tracked explicitly (unlike other containers) because
/// pulldown-cmark omits `Paragraph` events for tight list items — the item's
/// own range is the only boundary available in that case.
fn is_tracked_block(tag: &Tag) -> bool {
    matches!(
        tag,
        Tag::Paragraph
            | Tag::Heading { .. }
            | Tag::CodeBlock(_)
            | Tag::HtmlBlock
            | Tag::Table(_)
            | Tag::Item
    )
}

fn is_tracked_block_end(tag_end: &TagEnd) -> bool {
    matches!(
        tag_end,
        TagEnd::Paragraph
            | TagEnd::Heading(_)
            | TagEnd::CodeBlock
            | TagEnd::HtmlBlock
            | TagEnd::Table
            | TagEnd::Item
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usv_offsets_across_astral_char() {
        let content = "😀 hello world";
        // "😀" is one USV but two UTF-16 code units.
        let anchor = build_anchor(content, "rev1", 2, 7);
        assert_eq!(anchor.exact, "hello");
        assert_eq!(anchor.start, 2);
        assert_eq!(anchor.end, 7);
    }

    #[test]
    fn utf16_conversion_accounts_for_astral_chars() {
        let content = "😀 hello world";
        // In UTF-16, "😀" occupies indices 0-1, so "hello" starts at UTF-16 index 3.
        let anchor = build_anchor_from_utf16(content, "rev1", 3, 8);
        assert_eq!(anchor.exact, "hello");
        assert_eq!(anchor.start, 2);
        assert_eq!(anchor.end, 7);
    }

    #[test]
    fn context_capped_at_64_usvs() {
        let long_prefix = "a".repeat(100);
        let long_suffix = "b".repeat(100);
        let content = format!("{long_prefix}TARGET{long_suffix}");
        let start = long_prefix.chars().count();
        let end = start + 6;
        let anchor = build_anchor(&content, "rev1", start, end);
        assert_eq!(anchor.exact, "TARGET");
        assert_eq!(anchor.prefix.chars().count(), 64);
        assert_eq!(anchor.suffix.chars().count(), 64);
        assert_eq!(anchor.prefix, "a".repeat(64));
        assert_eq!(anchor.suffix, "b".repeat(64));
    }

    #[test]
    fn prefix_does_not_cross_paragraph_boundary() {
        let content = "First paragraph text.\n\nSecond paragraph target.";
        let start = content.find("target").unwrap();
        let end = start + "target".len();
        let anchor = build_anchor(content, "rev1", start, end);
        assert_eq!(anchor.exact, "target");
        assert_eq!(anchor.prefix, "Second paragraph ");
        assert!(!anchor.prefix.contains("First"));
    }

    #[test]
    fn suffix_does_not_cross_paragraph_boundary() {
        let content = "First target paragraph.\n\nSecond paragraph.";
        let start = content.find("target").unwrap();
        let end = start + "target".len();
        let anchor = build_anchor(content, "rev1", start, end);
        assert_eq!(anchor.exact, "target");
        assert_eq!(anchor.suffix, " paragraph.");
        assert!(!anchor.suffix.contains("Second"));
    }

    #[test]
    fn prefix_does_not_cross_heading_boundary() {
        let content = "# Heading One\n\nBody target text.";
        let start = content.find("target").unwrap();
        let end = start + "target".len();
        let anchor = build_anchor(content, "rev1", start, end);
        assert_eq!(anchor.prefix, "Body ");
        assert!(!anchor.prefix.contains("Heading"));
    }

    #[test]
    fn prefix_does_not_cross_code_block_boundary() {
        let content = "```\ncode here\n```\n\nProse target text.";
        let start = content.find("target").unwrap();
        let end = start + "target".len();
        let anchor = build_anchor(content, "rev1", start, end);
        assert_eq!(anchor.prefix, "Prose ");
        assert!(!anchor.prefix.contains("code"));
    }

    #[test]
    fn prefix_does_not_cross_tight_list_item_boundary() {
        // Tight list items don't get their own `Paragraph` events from
        // pulldown-cmark, so the item's own range is the only boundary
        // available; this must still be tracked, not just its containing
        // block quote/list/paragraph siblings.
        let content = "- one two three\n- target four five\n";
        let start = content.find("target").unwrap();
        let end = start + "target".len();
        let anchor = build_anchor(content, "rev1", start, end);
        assert_eq!(anchor.exact, "target");
        assert_eq!(anchor.prefix, "");
        assert!(!anchor.prefix.contains("one"));
    }

    #[test]
    fn tight_list_item_prefix_excludes_list_marker() {
        // Matches ui/src/lib/anchor.ts's `buildAnchorUsv`, which clamps to the
        // mdast paragraph node's range — starting after the marker, not at it.
        let content = "- alpha bravo\n- charlie delta\n";
        let start = content.find("delta").unwrap();
        let end = start + "delta".len();
        let anchor = build_anchor(content, "rev1", start, end);
        assert_eq!(anchor.exact, "delta");
        assert_eq!(anchor.prefix, "charlie ");
    }

    #[test]
    fn tight_list_item_prefix_excludes_indentation_and_marker() {
        // A top-level list item indented by up to 3 spaces still counts as
        // unindented per CommonMark; pulldown-cmark's `Item` range starts at
        // the indentation, but mdast's paragraph node starts after both the
        // indentation and the marker.
        let content = "   - alpha bravo\n   - charlie delta\n";
        let start = content.find("delta").unwrap();
        let end = start + "delta".len();
        let anchor = build_anchor(content, "rev1", start, end);
        assert_eq!(anchor.exact, "delta");
        assert_eq!(anchor.prefix, "charlie ");
    }

    #[test]
    fn tight_list_item_prefix_excludes_task_list_checkbox() {
        // GFM task-list checkboxes are part of the list item's own syntax, not
        // its content, per mdast (which advances the paragraph node's start
        // past the checkbox too).
        let content = "- [ ] alpha bravo\n- [x] charlie delta\n";
        let start = content.find("delta").unwrap();
        let end = start + "delta".len();
        let anchor = build_anchor(content, "rev1", start, end);
        assert_eq!(anchor.exact, "delta");
        assert_eq!(anchor.prefix, "charlie ");
    }

    #[test]
    fn context_of_a_line_with_its_marker_stops_at_the_blocks_around_it() {
        for (content, exact, prefix, suffix) in [
            ("- first\n- second\n- third\n", "- second", "", ""),
            ("- first\n  - second one\n", "  - second", "", " one"),
            ("Intro.\n\n> Quote.\n", "> Quote", "", "."),
            ("- first\n- [ ] second\n", "[ ] second", "- ", ""),
            ("- first one\n  - second\n", "first", "", " one"),
            ("> - first\n>   - second\n", ">   - second", "", ""),
            ("- first\n\n  more\n", "  more", "", ""),
            ("One.\n\n[a]: b\n\nTwo.\n", "a", "[", "]: b"),
        ] {
            let start = content.find(exact).unwrap();
            let anchor = build_anchor(content, "rev1", start, start + exact.len());
            assert_eq!(
                (&*anchor.prefix, &*anchor.suffix),
                (prefix, suffix),
                "{exact}"
            );
        }
    }
}
