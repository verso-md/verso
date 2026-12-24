//! Leaf blocks of a document, and the tokens that name them.
//!
//! A token lets a reader (typically an agent) point at a block without counting
//! lines: `verso read --anchors` prints them, and [`resolve`] finds the block
//! again. A token is made from the block's text alone, so it keeps working while
//! other blocks change and stops working when its own block does. Tokens are
//! computed on read, and never stored.
//!
//! Content is expected to be canonical ([`crate::canon::canonicalize`]).

use crate::anchor::indented_code_start;
use crate::canon::content_hash;
use crate::reanchor::{is_block_tag, is_block_tag_end};
use crate::slug::reader_options;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use serde::Serialize;
use std::collections::HashMap;
use std::ops::Range;

/// The fewest hex digits of a block's hash in its token.
const MIN_PREFIX: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    Heading,
    Paragraph,
    /// The first text of a list item. Further paragraphs, and any other block
    /// in the item, are blocks of their own kind.
    ListItem,
    /// A fenced or indented code block.
    Code,
    /// A table row, including the header row.
    TableRow,
    Html,
    FrontMatter,
}

/// A leaf block. Blocks don't overlap, and no two share a line.
///
/// Its text is its Markdown source, without list markers, task checkboxes or
/// block quote markers before it, and without blank lines around it. Fenced
/// code doesn't include the fence lines. Never empty: what has no text, such as
/// an empty list item or code block, isn't a block. Neither are thematic
/// breaks, link reference definitions, table delimiter rows and the `[!NOTE]`
/// line of a GitHub alert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub kind: BlockKind,
    /// Names the block within this content. See [`resolve`].
    pub token: String,
    /// Where the text starts, in Unicode scalar values, as in an
    /// [`Anchor`](crate::objects::Anchor).
    pub start: usize,
    /// Where the text ends (exclusive), in Unicode scalar values.
    pub end: usize,
    /// The text, in bytes.
    pub bytes: Range<usize>,
    /// The text and any code fences around it, in bytes.
    pub outer_bytes: Range<usize>,
    /// The first line of the text (1-based).
    pub start_line: usize,
    /// The last line of the text (1-based, inclusive).
    pub end_line: usize,
}

impl Block {
    /// The block's text in `content`, which it was split from.
    pub fn text<'a>(&self, content: &'a str) -> &'a str {
        &content[self.bytes.clone()]
    }
}

/// Why a token doesn't name a block.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    /// The block was edited or removed, or the token is malformed.
    #[error("no block has the token {token}")]
    NoSuchBlock { token: String },
    /// Identical blocks were added or removed, so it isn't known which one
    /// the token was for.
    #[error(
        "the token {token} was for one of {expected} identical block(s), but there are now {found}"
    )]
    CountChanged {
        token: String,
        expected: usize,
        found: usize,
    },
}

/// The leaf blocks of `content`, in order.
pub fn split(content: &str) -> Vec<Block> {
    split_with(content, MIN_PREFIX)
}

/// Find the block that `token` names in `content`, which may have changed since
/// the token was made.
///
/// If identical blocks were reordered, or as many were added as removed, the
/// token names the one at the same position among them.
pub fn resolve(content: &str, token: &str) -> Result<Block, TokenError> {
    resolve_with(content, token, MIN_PREFIX)
}

fn split_with(content: &str, min_prefix: usize) -> Vec<Block> {
    let spans = spans(content);
    let hashes: Vec<String> = spans
        .iter()
        .map(|span| content_hash(&content[span.bytes.clone()]))
        .collect();
    let tokens = tokens(&hashes, min_prefix);

    // Positions are counted from the previous one, to read `content` once.
    let (mut at, mut chars, mut line) = (0, 0, 1);
    let mut advance = |to: usize| {
        let passed = &content[at..to];
        chars += passed.chars().count();
        line += passed.matches('\n').count();
        at = to;
        (chars, line)
    };
    spans
        .into_iter()
        .zip(tokens)
        .map(|(span, token)| {
            let (start, start_line) = advance(span.bytes.start);
            let (end, end_line) = advance(span.bytes.end);
            Block {
                kind: span.kind,
                token,
                start,
                end,
                bytes: span.bytes,
                outer_bytes: span.outer_bytes,
                start_line,
                end_line,
            }
        })
        .collect()
}

/// The token of each block, given the hash of each block's text.
fn tokens(hashes: &[String], min_prefix: usize) -> Vec<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for hash in hashes {
        *counts.entry(hash).or_default() += 1;
    }

    // Long enough to differ from every other hash, which is to say from its
    // neighbors in sorted order.
    let mut distinct: Vec<&str> = counts.keys().copied().collect();
    distinct.sort_unstable();
    let mut lengths: HashMap<&str, usize> = distinct.iter().map(|h| (*h, min_prefix)).collect();
    for pair in distinct.windows(2) {
        let shared = pair[0]
            .bytes()
            .zip(pair[1].bytes())
            .take_while(|(a, b)| a == b)
            .count();
        for hash in pair {
            let length = lengths.get_mut(hash).expect("every hash has a length");
            *length = (*length).max(shared + 1);
        }
    }

    let mut seen: HashMap<&str, usize> = HashMap::new();
    hashes
        .iter()
        .map(|hash| {
            let prefix = &hash[..lengths[hash.as_str()]];
            let position = seen.entry(hash).or_default();
            *position += 1;
            match counts[hash.as_str()] {
                1 => prefix.to_string(),
                count => format!("{prefix}.{position}of{count}"),
            }
        })
        .collect()
}

fn resolve_with(content: &str, token: &str, min_prefix: usize) -> Result<Block, TokenError> {
    let no_such_block = || TokenError::NoSuchBlock {
        token: token.to_string(),
    };
    let (prefix, position, expected) = parse_token(token, min_prefix).ok_or_else(no_such_block)?;

    // The prefix may be longer or shorter than in today's token for the block,
    // if another block whose hash starts the same was removed or added.
    let mut matching: Vec<Block> = split_with(content, min_prefix)
        .into_iter()
        .filter(|block| content_hash(block.text(content)).starts_with(prefix))
        .collect();
    let first = matching.first().ok_or_else(no_such_block)?.text(content);
    if matching.iter().any(|block| block.text(content) != first) {
        return Err(no_such_block());
    }
    if matching.len() != expected {
        return Err(TokenError::CountChanged {
            token: token.to_string(),
            expected,
            found: matching.len(),
        });
    }
    Ok(matching.swap_remove(position - 1))
}

/// A token's hash prefix, its position among identical blocks (1-based), and
/// how many of those there were. `None` if [`tokens`] can't have made it.
fn parse_token(token: &str, min_prefix: usize) -> Option<(&str, usize, usize)> {
    let (prefix, position, count) = match token.split_once('.') {
        None => (token, 1, 1),
        Some((prefix, repeat)) => {
            let (position, count) = repeat.split_once("of")?;
            let (position, count): (usize, usize) = (position.parse().ok()?, count.parse().ok()?);
            // `parse` also takes numbers written another way, such as `+1` and `01`.
            let canonical = format!("{position}of{count}") == repeat;
            if !canonical || count < 2 || position < 1 || position > count {
                return None;
            }
            (prefix, position, count)
        }
    };
    (prefix.len() >= min_prefix).then_some((prefix, position, count))
}

struct Span {
    kind: BlockKind,
    bytes: Range<usize>,
    outer_bytes: Range<usize>,
}

/// An open leaf block.
struct Leaf {
    kind: BlockKind,
    /// The parser's range.
    range: Range<usize>,
    /// For code and HTML, from the first to the last line that isn't blank, as
    /// far as seen. Leaves out fences, and markers of containers before the
    /// first line.
    lines: Option<Range<usize>>,
    by_line: bool,
    indented: bool,
    fenced: bool,
}

impl Leaf {
    fn open(kind: BlockKind, tag: &Tag, range: Range<usize>) -> Self {
        Leaf {
            kind,
            range,
            lines: None,
            by_line: matches!(tag, Tag::CodeBlock(_) | Tag::HtmlBlock),
            indented: matches!(tag, Tag::CodeBlock(CodeBlockKind::Indented)),
            fenced: matches!(tag, Tag::CodeBlock(CodeBlockKind::Fenced(_))),
        }
    }

    /// Note the lines of code or HTML in `range`.
    fn add_lines(&mut self, content: &str, range: Range<usize>) {
        let mut start = range.start;
        for line in content[range].split_inclusive('\n') {
            if !line.trim().is_empty() {
                let end = start + line.trim_end_matches('\n').len();
                self.lines.get_or_insert(start..end).end = end;
            }
            start += line.len();
        }
    }

    fn close(self, content: &str) -> Option<Span> {
        let bytes = if self.by_line {
            let lines = self.lines?;
            if self.indented {
                indented_code_start(content, lines.start)..lines.end
            } else {
                lines
            }
        } else {
            trim(content, self.range.clone())?
        };
        let outer_bytes = if self.fenced {
            // The last line of unclosed code may end in spaces that `trim` drops.
            let fenced = trim(content, self.range)?;
            fenced.start..fenced.end.max(bytes.end)
        } else {
            bytes.clone()
        };
        Some(Span {
            kind: self.kind,
            bytes,
            outer_bytes,
        })
    }
}

/// `range` without surrounding spaces, tabs and line breaks. `None` if nothing
/// is left.
fn trim(content: &str, range: Range<usize>) -> Option<Range<usize>> {
    let blank = [' ', '\t', '\n'];
    let text = &content[range.clone()];
    let start = range.start + (text.len() - text.trim_start_matches(blank).len());
    let end = range.start + text.trim_end_matches(blank).len();
    (start < end).then_some(start..end)
}

fn leaf_kind(tag: &Tag) -> Option<BlockKind> {
    Some(match tag {
        Tag::Heading { .. } => BlockKind::Heading,
        Tag::Paragraph => BlockKind::Paragraph,
        Tag::CodeBlock(_) => BlockKind::Code,
        Tag::TableHead | Tag::TableRow => BlockKind::TableRow,
        Tag::HtmlBlock => BlockKind::Html,
        _ => return None,
    })
}

fn is_leaf_end(tag: &TagEnd) -> bool {
    matches!(
        tag,
        TagEnd::Heading(_)
            | TagEnd::Paragraph
            | TagEnd::CodeBlock
            | TagEnd::TableHead
            | TagEnd::TableRow
            | TagEnd::HtmlBlock
    )
}

/// What can hold paragraphs.
enum Container {
    Item { has_text: bool },
    Quote,
}

/// The end of the front matter `content` starts with, or 0.
///
/// This is the SPA's rule (remark-frontmatter): from a first line of `---` or
/// `+++` to the next line like it, whatever is between. pulldown-cmark differs
/// on blank and missing lines, and on where front matter can be.
pub(crate) fn front_matter_end(content: &str) -> usize {
    let mut lines = content.split_inclusive('\n');
    let first = lines.next().unwrap_or_default();
    let fence = first.trim_end();
    if fence != "---" && fence != "+++" {
        return 0;
    }
    let mut start = first.len();
    for line in lines {
        if line.trim_end() == fence {
            return start + fence.len();
        }
        start += line.len();
    }
    0
}

fn spans(content: &str) -> Vec<Span> {
    let mut out = Vec::new();
    let body = front_matter_end(content);
    if body > 0 {
        out.push(Span {
            kind: BlockKind::FrontMatter,
            bytes: 0..body,
            outer_bytes: 0..body,
        });
    }
    let options = reader_options()
        - Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
        - Options::ENABLE_PLUSES_DELIMITED_METADATA_BLOCKS;

    let mut containers: Vec<Container> = Vec::new();
    let mut leaf: Option<Leaf> = None;
    // Text directly in a tight list item, which the parser gives without a
    // paragraph around it.
    let mut item_text: Option<Range<usize>> = None;

    for (event, range) in Parser::new_ext(&content[body..], options).into_offset_iter() {
        let range = body + range.start..body + range.end;
        if let Some(open) = leaf.as_mut() {
            match &event {
                Event::Text(_) | Event::Html(_) if open.by_line => open.add_lines(content, range),
                Event::End(tag) if is_leaf_end(tag) => {
                    out.extend(leaf.take().and_then(|leaf| leaf.close(content)));
                }
                _ => {}
            }
            continue;
        }

        let block_edge = match &event {
            Event::Start(tag) => is_block_tag(tag),
            Event::End(tag) => is_block_tag_end(tag),
            Event::Rule => true,
            _ => false,
        };
        if !block_edge {
            if !matches!(event, Event::TaskListMarker(_)) {
                let text = item_text.get_or_insert_with(|| {
                    // The range of an escaped character leaves out its backslash.
                    let escaped = content[..range.start].ends_with('\\');
                    range.start - usize::from(escaped)..range.end
                });
                text.end = text.end.max(range.end);
            }
            continue;
        }

        if let Some(bytes) = item_text.take().and_then(|text| trim(content, text)) {
            out.push(Span {
                kind: text_kind(&mut containers),
                outer_bytes: bytes.clone(),
                bytes,
            });
        }
        match &event {
            Event::Start(Tag::Item) => containers.push(Container::Item { has_text: false }),
            Event::Start(Tag::BlockQuote(_)) => containers.push(Container::Quote),
            Event::End(TagEnd::Item | TagEnd::BlockQuote(_)) => {
                containers.pop();
            }
            Event::Start(tag) => {
                leaf = leaf_kind(tag).map(|kind| {
                    let kind = match kind {
                        BlockKind::Paragraph => text_kind(&mut containers),
                        kind => kind,
                    };
                    Leaf::open(kind, tag, range)
                });
            }
            _ => {}
        }
    }
    out
}

/// The kind of the next text: `ListItem` if it is the first directly in a list
/// item.
fn text_kind(containers: &mut [Container]) -> BlockKind {
    match containers.last_mut() {
        Some(Container::Item { has_text }) if !*has_text => {
            *has_text = true;
            BlockKind::ListItem
        }
        _ => BlockKind::Paragraph,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canon::canonicalize;
    use proptest::prelude::*;
    use BlockKind::*;

    /// Each block's kind and text, checking the positions of each.
    #[track_caller]
    fn blocks(content: &str) -> Vec<(BlockKind, &str)> {
        check(content);
        split(content)
            .iter()
            .map(|block| (block.kind, block.text(content)))
            .collect()
    }

    /// Check what holds for any content.
    #[track_caller]
    fn check(content: &str) {
        let lines: Vec<&str> = content.split('\n').collect();
        let mut last_line = 0;
        let mut last_outer_line = 0;
        for block in split(content) {
            let text = block.text(content);
            assert!(!text.trim().is_empty());
            let by_chars: String = content
                .chars()
                .skip(block.start)
                .take(block.end - block.start)
                .collect();
            assert_eq!(by_chars, text);

            assert!(block.start_line > last_line, "two blocks share a line");
            last_line = block.end_line;
            let in_lines = lines[block.start_line - 1..block.end_line].join("\n");
            assert!(in_lines.contains(text), "{in_lines:?} lacks {text:?}");

            let line_at = |byte: usize| content[..byte].matches('\n').count() + 1;
            assert!(line_at(block.outer_bytes.start) > last_outer_line);
            last_outer_line = line_at(block.outer_bytes.end);
            assert!(block.outer_bytes.start <= block.bytes.start);
            assert!(block.outer_bytes.end >= block.bytes.end);

            assert_eq!(resolve(content, &block.token).as_ref(), Ok(&block));
        }
    }

    /// The token of the only block with this text.
    #[track_caller]
    fn token(content: &str, text: &str) -> String {
        let mut found = split(content)
            .into_iter()
            .filter(|block| block.text(content) == text);
        let block = found.next().expect("no such block");
        assert!(found.next().is_none(), "several such blocks");
        block.token
    }

    #[test]
    fn headings_and_paragraphs() {
        assert_eq!(
            blocks("# One #\n\nTwo\nlines\n===\n\n  a *b*\n  \\*c  \n\n#\n\n***\n\n> q\n> r\n"),
            [
                (Heading, "# One #"),
                (Heading, "Two\nlines\n==="),
                (Paragraph, "a *b*\n  \\*c"),
                (Heading, "#"),
                (Paragraph, "q\n> r"),
            ]
        );
        assert_eq!(blocks("\n"), []);
    }

    #[test]
    fn nested_lists() {
        assert_eq!(
            blocks("- a\n  wrapped\n  - *b*\n    1. c\n- \n- - d\n"),
            [
                (ListItem, "a\n  wrapped"),
                (ListItem, "*b*"),
                (ListItem, "c"),
                (ListItem, "d"),
            ]
        );
        // Loose, with other blocks in the item.
        assert_eq!(
            blocks("- a\n\n  more\n\n  > quoted\n\n  - b\n\n- c\n"),
            [
                (ListItem, "a"),
                (Paragraph, "more"),
                (Paragraph, "quoted"),
                (ListItem, "b"),
                (ListItem, "c"),
            ]
        );
        // Tight, with text on both sides of a block.
        assert_eq!(
            blocks("- a\n  # h\n  c\n"),
            [(ListItem, "a"), (Heading, "# h"), (Paragraph, "c")]
        );
    }

    #[test]
    fn list_item_text_starts_after_the_marker_and_checkbox() {
        assert_eq!(
            blocks("- [ ] a\n- [x] \\*b\n- ![i](x)\n- <b>c</b>\n- &amp; d\\\n"),
            [
                (ListItem, "a"),
                (ListItem, "\\*b"),
                (ListItem, "![i](x)"),
                (ListItem, "<b>c</b>"),
                (ListItem, "&amp; d\\"),
            ]
        );
        assert_eq!(
            blocks("- [ ] a\n\n- b\n"),
            [(ListItem, "a"), (ListItem, "b")]
        );
    }

    #[test]
    fn table_rows() {
        let content = "| a | b |\n|---|---|\n| x | x |\n| y | x |\n| x | x |\n";
        assert_eq!(
            blocks(content),
            [
                (TableRow, "| a | b |"),
                (TableRow, "| x | x |"),
                (TableRow, "| y | x |"),
                (TableRow, "| x | x |"),
            ]
        );
        let tokens: Vec<String> = split(content).into_iter().map(|b| b.token).collect();
        assert!(tokens[1].ends_with(".1of2"), "{}", tokens[1]);
        assert!(!tokens[2].contains('.'), "{}", tokens[2]);
        assert!(tokens[3].ends_with(".2of2"), "{}", tokens[3]);
        assert_eq!(resolve(content, &tokens[3]).unwrap().start_line, 5);

        assert_eq!(
            blocks("> | a |\n> |---|\n> | b |\n"),
            [(TableRow, "| a |"), (TableRow, "| b |")]
        );
    }

    #[test]
    fn code_leaves_out_fences_and_blank_lines_around_it() {
        let content = "```rust\n\n  a\n\nb\n\n```\n";
        assert_eq!(blocks(content), [(Code, "  a\n\nb")]);
        let block = &split(content)[0];
        assert_eq!((block.start_line, block.end_line), (3, 5));
        assert_eq!(
            &content[block.outer_bytes.clone()],
            content.trim_end_matches('\n')
        );

        assert_eq!(blocks("```\n```\n\n~~~\n\n~~~\n"), []);
        assert_eq!(blocks("```\nunclosed  \n"), [(Code, "unclosed  ")]);
        assert_eq!(
            blocks("````\n```\n# no heading\n```\n````\n"),
            [(Code, "```\n# no heading\n```")]
        );
        // In containers, whose markers stay in lines after the first.
        assert_eq!(
            blocks("- ```\n    a\n  b\n  ```\n\n> ```\n>\n> c\n> d\n>\n> ```\n"),
            [(Code, "  a\n  b"), (Code, "c\n> d")]
        );
    }

    #[test]
    fn indented_code_keeps_its_indent() {
        assert_eq!(
            blocks("    a\n\n      b\n\ntext\n\n\tc\n"),
            [
                (Code, "    a\n\n      b"),
                (Paragraph, "text"),
                (Code, "\tc")
            ]
        );
        assert_eq!(blocks("-     a\n      b\n"), [(Code, "    a\n      b")]);
    }

    #[test]
    fn front_matter_and_html() {
        assert_eq!(
            blocks("---\ntitle: x\n---\n\n<div>\n  hi\n</div>\n\n- <p>\n  y\n"),
            [
                (FrontMatter, "---\ntitle: x\n---"),
                (Html, "<div>\n  hi\n</div>"),
                (Html, "<p>\n  y"),
            ]
        );
        assert_eq!(
            blocks("+++\na = 1\n+++\n"),
            [(FrontMatter, "+++\na = 1\n+++")]
        );
    }

    #[test]
    fn front_matter_is_only_at_the_start() {
        assert_eq!(
            blocks("---\nt: x\n---\n\n---\none\n\n# H\n\n---\n\n+++\ntwo\n+++\n"),
            [
                (FrontMatter, "---\nt: x\n---"),
                (Paragraph, "one"),
                (Heading, "# H"),
                (Paragraph, "+++\ntwo\n+++"),
            ]
        );
        // Blank lines, no lines, and `...`, as in the SPA.
        assert_eq!(
            blocks("---\n\nt: é\n\n---  \nb\n"),
            [(FrontMatter, "---\n\nt: é\n\n---"), (Paragraph, "b")]
        );
        assert_eq!(
            blocks("+++\n+++\n\nb\n"),
            [(FrontMatter, "+++\n+++"), (Paragraph, "b")]
        );
        assert_eq!(blocks("---\nt: x\n...\n"), [(Paragraph, "t: x\n...")]);
        assert_eq!(blocks("---\n\na\n"), [(Paragraph, "a")]);
    }

    #[test]
    fn an_alerts_marker_is_not_text() {
        assert_eq!(blocks("> [!NOTE]\n> hi\n"), [(Paragraph, "hi")]);
    }

    #[test]
    fn positions_are_in_unicode_scalar_values() {
        let content = "# Café 😀\n\n- 日本\n- naïve\n";
        assert_eq!(
            blocks(content),
            [
                (Heading, "# Café 😀"),
                (ListItem, "日本"),
                (ListItem, "naïve")
            ]
        );
        let positions: Vec<_> = split(content)
            .iter()
            .map(|b| (b.start, b.end, b.start_line))
            .collect();
        assert_eq!(positions, [(0, 8, 1), (12, 14, 3), (17, 22, 4)]);
    }

    #[test]
    fn an_edit_changes_only_its_own_blocks_token() {
        let old = "# Title\n\nFirst.\n\n- one\n- two\n\n| a |\n|---|\n| b |\n";
        let new = old.replace("First.", "First, edited at some length.");
        for block in split(old) {
            let text = block.text(old);
            if text == "First." {
                let error = TokenError::NoSuchBlock {
                    token: block.token.clone(),
                };
                assert_eq!(resolve(&new, &block.token), Err(error));
            } else {
                assert_eq!(token(&new, text), block.token);
                assert_eq!(resolve(&new, &block.token).unwrap().text(&new), text);
            }
        }
    }

    #[test]
    fn a_changed_number_of_identical_blocks_is_an_error() {
        let copies = |n: usize| "Same.\n\n".repeat(n) + "Other.\n";
        let changed = |token: &str, expected, found| {
            Err(TokenError::CountChanged {
                token: token.to_string(),
                expected,
                found,
            })
        };

        let [one, _] = &split(&copies(1))[..] else {
            panic!()
        };
        assert_eq!(resolve(&copies(2), &one.token), changed(&one.token, 1, 2));
        for block in &split(&copies(2))[..2] {
            for n in [1, 3] {
                let result = resolve(&copies(n), &block.token);
                assert_eq!(result, changed(&block.token, 2, n));
            }
            assert!(matches!(
                resolve("Other.\n", &block.token),
                Err(TokenError::NoSuchBlock { .. })
            ));
        }
        // A list item and a paragraph can be identical too.
        let mixed = "- Same.\n\nSame.\n";
        assert!(split(mixed)[1].token.ends_with(".2of2"));
        check(mixed);
    }

    #[test]
    fn tokens_that_were_never_given_out_name_nothing() {
        let content = "Same.\n\nSame.\n\nOther.\n";
        let hash = content_hash("Other.");
        assert!(resolve(content, &hash[..8]).is_ok());
        let same = &content_hash("Same.")[..8];
        for bad in [
            String::new(),
            hash[..7].to_string(),
            hash[..8].to_uppercase() + "G",
            format!("{}.1of1", &hash[..8]),
            format!("{same}.0of2"),
            format!("{same}.3of2"),
            format!("{same}.2"),
            format!("{same}.of2"),
            format!("{same}.+1of2"),
            format!("{same}.1of+2"),
            format!("{same}.01of2"),
            format!("{same}.1of02"),
        ] {
            assert!(
                matches!(resolve(content, &bad), Err(TokenError::NoSuchBlock { .. })),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_token_never_matches_two_texts() {
        // With a minimum of one digit, many of these need a longer prefix.
        let paragraphs: Vec<String> = (0..100).map(|i| format!("Paragraph {i}")).collect();
        let content = paragraphs.join("\n\n") + "\n";
        let all = split_with(&content, 1);
        assert!(all.iter().any(|b| b.token.len() == 1 || b.token.len() == 2));
        assert!(all.iter().any(|b| b.token.len() > 2));
        for (i, block) in all.iter().enumerate() {
            let matching = all
                .iter()
                .filter(|b| content_hash(b.text(&content)).starts_with(&block.token));
            assert_eq!(matching.count(), 1);
            assert_eq!(resolve_with(&content, &block.token, 1).as_ref(), Ok(block));

            // The longer token still works once nothing else shares the prefix.
            let alone = format!("{}\n", paragraphs[i]);
            assert!(resolve_with(&alone, &block.token, 1).is_ok());
            // The shorter one from then doesn't, once something does.
            let short = &split_with(&alone, 1)[0].token;
            if short.len() < block.token.len() {
                let error = resolve_with(&content, short, 1).unwrap_err();
                assert!(matches!(error, TokenError::NoSuchBlock { .. }));
            }
        }
    }

    proptest! {
        #[test]
        fn any_content_splits_consistently(
            pieces in proptest::collection::vec(
                prop_oneof![
                    Just("- "), Just("1. "), Just("[ ] "), Just("> "), Just("# "),
                    Just("```"), Just("~~~"), Just("---"), Just("==="), Just("+++"),
                    Just("|"), Just("|-|"), Just("| a |"), Just("  "), Just("    "),
                    Just("\t"), Just("\\"), Just("<div>"), Just("<!--"), Just("-->"),
                    Just("[a]: b"), Just("[a]"), Just("*"), Just("`"), Just("é"),
                    Just("😀"), Just("a"), Just("b"), Just("&amp;"), Just("\u{a0}"),
                    Just("\n"), Just("\n"), Just("\n"), Just("\n\n"),
                ],
                0..40,
            )
        ) {
            check(&canonicalize(&pieces.concat()));
        }
    }
}
