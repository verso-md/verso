//! Splits a Markdown document into heading-bounded sections of plain text.
//!
//! A section's `body` is newline-aligned with its source: line `i` of the body
//! holds the text of source line `line_start + i`, and lines that are only
//! syntax (the heading itself, code fences, front matter) are empty. A match
//! in the body therefore maps to a source line by counting newlines.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;

use pulldown_cmark::{Event, HeadingLevel, Parser, Tag, TagEnd};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use verso_core::slug;

use super::snippet::preview;

/// The longest section body, in bytes. Longer sections are split.
pub const MAX_BODY_BYTES: usize = 4_000;

/// Separates the headings of a breadcrumb.
const BREADCRUMB_SEPARATOR: &str = " > ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// The headings leading here, joined with ` > `. The document's title is
    /// left out, so this is empty for text above the first heading and for
    /// text directly under the title.
    pub heading: String,
    /// The heading's anchor ID. `None` above the first heading.
    pub heading_slug: Option<String>,
    /// 1-based source line that `body` starts on.
    pub line_start: usize,
    /// 1-based source line of the section's last text or syntax.
    pub line_end: usize,
    /// Newline-aligned plain text, at most [`MAX_BODY_BYTES`] long.
    pub body: String,
    /// SHA-256 of the title, breadcrumb and whitespace-normalized body.
    /// Independent of where in the document the section is.
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkedDoc {
    /// The first level-1 heading, or the fallback when there is none.
    pub title: String,
    pub sections: Vec<Section>,
    pub line_count: usize,
}

impl ChunkedDoc {
    /// The beginning of the document's text, on one line.
    pub fn preview(&self) -> String {
        // A title directly followed by another heading has no text of its own.
        let mut bodies = self.sections.iter().map(|s| &s.body);
        let first_text = bodies.find(|body| !body.trim().is_empty());
        first_text.map_or_else(String::new, |body| preview(body))
    }
}

/// Compose to NFC, so text matches however its accents were typed. The
/// tokenizer would otherwise split a word at a combining mark.
pub fn nfc(text: &str) -> String {
    text.nfc().collect()
}

/// Split `source` into sections. `fallback_title` is used when the document
/// has no level-1 heading.
pub fn chunk(source: &str, fallback_title: &str) -> ChunkedDoc {
    let markdown = normalize_source(source);
    let markdown = markdown.as_ref();
    let lines = LineIndex::new(markdown);
    let ids: HashMap<usize, String> = slug::heading_ids(markdown)
        .into_iter()
        .map(|h| (h.start, h.id))
        .collect();

    let mut raw: Vec<RawSection> = Vec::new();
    // Text above the first heading. Its first line is set by its first text,
    // which skips front matter.
    let mut current = RawSection::default();
    let mut title: Option<String> = None;
    let mut stack: Vec<(HeadingLevel, String)> = Vec::new();
    let mut heading: Option<HeadingText> = None;
    let mut in_metadata = false;
    let mut html = HtmlStripper::default();

    let parser = Parser::new_ext(markdown, slug::reader_options());
    for (event, range) in parser.into_offset_iter() {
        match event {
            Event::Start(Tag::MetadataBlock(_)) => in_metadata = true,
            Event::End(TagEnd::MetadataBlock(_)) => in_metadata = false,
            _ if in_metadata => {}

            Event::Start(Tag::Heading { .. }) => {
                let line = lines.line_of(range.start);
                let previous = std::mem::replace(
                    &mut current,
                    RawSection {
                        body: AlignedText::starting_at(line),
                        heading_slug: ids.get(&range.start).cloned(),
                        ..Default::default()
                    },
                );
                raw.push(previous.ending_at(lines.last_text_line(markdown, line)));
                heading = Some(HeadingText::default());
            }
            Event::End(TagEnd::Heading(level)) => {
                let text = heading.take().unwrap_or_default().finish();
                while stack.last().is_some_and(|(l, _)| *l >= level) {
                    stack.pop();
                }
                if level == HeadingLevel::H1 && title.is_none() && !text.is_empty() {
                    // The title is indexed once, on the document's own
                    // record. In every breadcrumb it would make one title
                    // match fill the results with this document's sections.
                    title = Some(text);
                } else {
                    stack.push((level, text));
                }
                current.heading = breadcrumb(&stack);
            }
            ref event if heading.is_some() => {
                if let Some(text) = heading.as_mut() {
                    text.push(event);
                }
            }

            Event::Text(text) => current.body.push(&text, &range, markdown, &lines),
            Event::Code(code) => {
                let code = code_span_text(&code, &markdown[range.clone()]);
                current.body.push(&code, &range, markdown, &lines);
            }
            Event::Start(Tag::HtmlBlock) => html = HtmlStripper::default(),
            Event::Html(chunk) => {
                let text = decode_lines(&html.strip(&chunk));
                current.body.push(&text, &range, markdown, &lines);
            }
            // Cells of a row share a line, and so may the words around `<br>`.
            Event::Start(Tag::TableCell) => current.body.space = true,
            Event::InlineHtml(tag) if is_br(&tag) => current.body.space = true,
            _ => {}
        }
    }
    raw.push(current.ending_at(lines.last_text_line(markdown, lines.count() + 1)));

    let title = title.unwrap_or_else(|| nfc(fallback_title));
    let mut sections = Vec::new();
    for section in raw {
        // Every heading gets a section, so it can be found even with nothing
        // under it. Without a heading there has to be some text.
        if section.heading_slug.is_some() || !section.body.text.trim().is_empty() {
            split_section(section, &title, &mut sections);
        }
    }
    ChunkedDoc {
        title,
        sections,
        line_count: lines.count(),
    }
}

/// A heading that a URL can link to, in Markdown or in raw HTML. Only the
/// former start a [`Section`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    pub id: String,
    /// 1-based source line of the heading.
    pub line_start: usize,
    /// 1-based source line of the last text or syntax before the next heading.
    pub line_end: usize,
}

/// The headings of `source` in document order, with the anchor IDs that the
/// reader gives them.
pub fn anchors(source: &str) -> Vec<Anchor> {
    let markdown = normalize_source(source);
    let markdown = markdown.as_ref();
    let lines = LineIndex::new(markdown);
    let ids = slug::heading_ids(markdown);
    let starts: Vec<usize> = ids.iter().map(|h| lines.line_of(h.start)).collect();
    let anchor = |(i, heading): (usize, slug::HeadingId)| {
        let line_start = starts[i];
        let next = starts.get(i + 1).copied().unwrap_or(lines.count() + 1);
        Anchor {
            id: heading.id,
            line_start,
            // Two can be on one line.
            line_end: lines.last_text_line(markdown, next).max(line_start),
        }
    };
    ids.into_iter().enumerate().map(anchor).collect()
}

/// Drop a byte order mark and use `\n` line endings, as committing the
/// document would. Neither changes the line numbers.
fn normalize_source(source: &str) -> Cow<'_, str> {
    let source = source.trim_start_matches('\u{FEFF}');
    if source.contains('\r') {
        Cow::Owned(source.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(source)
    }
}

fn breadcrumb(stack: &[(HeadingLevel, String)]) -> String {
    let headings: Vec<&str> = stack
        .iter()
        .map(|(_, text)| text.as_str())
        .filter(|text| !text.is_empty())
        .collect();
    headings.join(BREADCRUMB_SEPARATOR)
}

/// Maps byte offsets to 1-based line numbers.
struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    fn new(text: &str) -> Self {
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        // A final newline ends the last line; it doesn't start another.
        if starts.len() > 1 && starts.last() == Some(&text.len()) {
            starts.pop();
        }
        Self { starts }
    }

    fn count(&self) -> usize {
        self.starts.len()
    }

    fn line_of(&self, offset: usize) -> usize {
        self.starts.partition_point(|&start| start <= offset)
    }

    /// The last line before line `before` that isn't blank, or 0.
    fn last_text_line(&self, markdown: &str, before: usize) -> usize {
        let end = self
            .starts
            .get(before - 1)
            .copied()
            .unwrap_or(markdown.len());
        match markdown[..end].trim_end().len() {
            0 => 0,
            len => self.line_of(len - 1),
        }
    }
}

/// A section before it is split and hashed.
#[derive(Default)]
struct RawSection {
    heading: String,
    heading_slug: Option<String>,
    line_end: usize,
    body: AlignedText,
}

impl RawSection {
    fn ending_at(mut self, line: usize) -> Self {
        self.line_end = line.max(self.body.first_line);
        self
    }
}

/// Text whose line breaks follow the source's.
#[derive(Default)]
struct AlignedText {
    text: String,
    /// Source line of the start of `text`; 0 until it is known.
    first_line: usize,
    /// Source line of the end of `text`.
    line: usize,
    /// The next text on this line is another word.
    space: bool,
}

impl AlignedText {
    fn starting_at(line: usize) -> Self {
        Self {
            first_line: line,
            line,
            ..Default::default()
        }
    }

    /// Append text that came from `range` of the source.
    fn push(&mut self, text: &str, range: &Range<usize>, markdown: &str, lines: &LineIndex) {
        if text.is_empty() {
            return;
        }
        let line = lines.line_of(range.start);
        if self.first_line == 0 {
            self.first_line = line;
            self.line = line;
        }
        while self.line < line {
            self.text.push('\n');
            self.line += 1;
        }
        let at_word_end = !self.text.is_empty() && !self.text.ends_with(char::is_whitespace);
        if std::mem::take(&mut self.space) && at_word_end {
            self.text.push(' ');
        }
        let breaks = count_newlines(text);
        if breaks == count_newlines(&markdown[range.clone()]) {
            self.text.push_str(text);
            self.line += breaks;
        } else {
            // A line break the source doesn't have, such as `&#10;`.
            self.text.push_str(&text.replace('\n', " "));
        }
    }
}

fn count_newlines(text: &str) -> usize {
    text.bytes().filter(|&b| b == b'\n').count()
}

/// Collects a heading's visible text. Image descriptions don't count, as in
/// the heading's anchor ID.
#[derive(Default)]
struct HeadingText {
    text: String,
    image_depth: usize,
}

impl HeadingText {
    fn push(&mut self, event: &Event) {
        match event {
            Event::Start(Tag::Image { .. }) => self.image_depth += 1,
            Event::End(TagEnd::Image) => self.image_depth = self.image_depth.saturating_sub(1),
            Event::Text(t) | Event::Code(t) if self.image_depth == 0 => self.text.push_str(t),
            Event::SoftBreak | Event::HardBreak => self.text.push(' '),
            Event::InlineHtml(tag) if is_br(tag) => self.text.push(' '),
            _ => {}
        }
    }

    fn finish(self) -> String {
        nfc(&collapse_whitespace(&self.text))
    }
}

pub fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_br(tag: &str) -> bool {
    tag.get(..3).is_some_and(|t| t.eq_ignore_ascii_case("<br"))
}

/// The text of a code span. The parser turns line breaks inside one into
/// spaces, so a span over several lines is read from its source instead,
/// without the indentation or `>` that its later lines may start with.
fn code_span_text<'a>(code: &'a str, source: &str) -> Cow<'a, str> {
    if !source.contains('\n') {
        return Cow::Borrowed(code);
    }
    let lines: Vec<&str> = source
        .trim_matches('`')
        .split('\n')
        .enumerate()
        .map(|(i, line)| match i {
            0 => line,
            _ => line.trim_start_matches([' ', '\t', '>']),
        })
        .collect();
    Cow::Owned(lines.join("\n"))
}

/// Removes tags and comments from an HTML block, which arrives in pieces
/// (usually lines) that a tag or comment may span. Line breaks are kept.
#[derive(Default)]
struct HtmlStripper {
    state: HtmlState,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum HtmlState {
    #[default]
    Text,
    Tag {
        quote: Option<char>,
    },
    Comment,
}

impl HtmlStripper {
    fn strip(&mut self, html: &str) -> String {
        let mut out = String::with_capacity(html.len());
        let mut rest = html;
        while let Some(c) = rest.chars().next() {
            let mut len = c.len_utf8();
            match self.state {
                HtmlState::Text if rest.starts_with("<!--") => {
                    self.state = HtmlState::Comment;
                    len = 4;
                }
                HtmlState::Text if starts_tag(rest) => {
                    self.state = HtmlState::Tag { quote: None };
                    out.push(' ');
                }
                HtmlState::Text => out.push(c),
                HtmlState::Comment if rest.starts_with("-->") => {
                    self.state = HtmlState::Text;
                    len = 3;
                }
                HtmlState::Tag { quote: None } if c == '>' => self.state = HtmlState::Text,
                HtmlState::Tag { quote: None } if c == '"' || c == '\'' => {
                    self.state = HtmlState::Tag { quote: Some(c) };
                }
                HtmlState::Tag { quote: Some(q) } if c == q => {
                    self.state = HtmlState::Tag { quote: None };
                }
                HtmlState::Tag { .. } | HtmlState::Comment if c == '\n' => out.push(c),
                HtmlState::Tag { .. } | HtmlState::Comment => {}
            }
            rest = &rest[len..];
        }
        out
    }
}

/// Decode character references, keeping the number of lines: one can stand for
/// a line break.
fn decode_lines(text: &str) -> String {
    let lines = text.split('\n');
    lines
        .map(|line| slug::decode_entities(line).replace('\n', " "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether `html`, which may start with `<`, starts with a tag rather than
/// with a literal `<`.
fn starts_tag(html: &str) -> bool {
    html.strip_prefix('<')
        .and_then(|rest| rest.chars().next())
        .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?'))
}

/// Append the section to `out`, in as many pieces as its length needs.
fn split_section(section: RawSection, title: &str, out: &mut Vec<Section>) {
    // Composing doesn't touch line breaks, so the body stays aligned.
    let body = nfc(&section.body.text);
    let mut rest = body.trim_end();
    let mut line = section.body.first_line;
    loop {
        let (piece, tail) = rest.split_at(split_point(rest));
        let next = tail.trim_start();
        let next_line = line + count_newlines(&rest[..rest.len() - next.len()]);
        let piece = piece.trim_end();
        let line_end = if next.is_empty() {
            section.line_end
        } else {
            line + count_newlines(piece)
        };
        out.push(Section {
            hash: section_hash(title, &section.heading, piece),
            heading: section.heading.clone(),
            heading_slug: section.heading_slug.clone(),
            line_start: line,
            line_end,
            body: piece.to_string(),
        });
        if next.is_empty() {
            return;
        }
        rest = next;
        line = next_line;
    }
}

/// Where to end the first piece of `text`: all of it if it fits, otherwise
/// the last paragraph, line or word that does.
fn split_point(text: &str) -> usize {
    if text.len() <= MAX_BODY_BYTES {
        return text.len();
    }
    let mut limit = MAX_BODY_BYTES;
    while !text.is_char_boundary(limit) {
        limit -= 1;
    }
    let window = &text[..limit];
    // The lines above the first text (the heading's own) aren't a paragraph.
    let content = window.len() - window.trim_start().len();
    let after_content = |i: &usize| *i > content;
    last_blank_line(window)
        .filter(after_content)
        .or_else(|| window.rfind('\n').filter(after_content))
        .or_else(|| window.rfind(char::is_whitespace).filter(after_content))
        .unwrap_or(limit)
}

/// The start of the last run of blank lines in `text`.
fn last_blank_line(text: &str) -> Option<usize> {
    let mut end = text.len();
    while let Some(newline) = text[..end].rfind('\n') {
        let before = text[..newline].trim_end_matches([' ', '\t']);
        if before.ends_with('\n') {
            return Some(before.trim_end().len());
        }
        end = newline;
    }
    None
}

fn section_hash(title: &str, heading: &str, body: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(title.as_bytes());
    hasher.update(b"\n");
    hasher.update(heading.as_bytes());
    hasher.update(b"\n");
    hasher.update(collapse_whitespace(body).as_bytes());
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The source line of the first `needle` in any body.
    fn line_of(doc: &ChunkedDoc, needle: &str) -> usize {
        doc.sections
            .iter()
            .find_map(|s| {
                let pos = s.body.find(needle)?;
                Some(s.line_start + count_newlines(&s.body[..pos]))
            })
            .unwrap_or_else(|| panic!("{needle:?} not found in {doc:#?}"))
    }

    /// Check that each needle is found on the line the source has it on.
    fn assert_aligned(source: &str, needles: &[&str]) {
        let doc = chunk(source, "doc");
        for needle in needles {
            let expected = source
                .lines()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} not in the source"))
                + 1;
            assert_eq!(line_of(&doc, needle), expected, "line of {needle:?}");
        }
    }

    fn headings(doc: &ChunkedDoc) -> Vec<&str> {
        doc.sections.iter().map(|s| s.heading.as_str()).collect()
    }

    fn slugs(doc: &ChunkedDoc) -> Vec<Option<&str>> {
        doc.sections
            .iter()
            .map(|s| s.heading_slug.as_deref())
            .collect()
    }

    #[test]
    fn breadcrumbs_follow_nesting_and_leave_out_the_title() {
        let doc = chunk(
            "intro\n\n# Title\n\na\n\n## One\n\n### Deep\n\n#### Deeper\n\n## Two\n\n# Second\n\n## Three\n",
            "doc",
        );
        assert_eq!(doc.title, "Title");
        assert_eq!(
            headings(&doc),
            [
                "",
                "",
                "One",
                "One > Deep",
                "One > Deep > Deeper",
                "Two",
                "Second",
                "Second > Three"
            ]
        );
        assert_eq!(slugs(&doc)[..3], [None, Some("title"), Some("one")]);
    }

    #[test]
    fn title_falls_back_when_there_is_no_level_one_heading() {
        assert_eq!(chunk("## Sub\n\ntext\n", "my-doc").title, "my-doc");
        assert_eq!(chunk("# ![logo](l.png)\n", "my-doc").title, "my-doc");
        assert_eq!(chunk("Set *up*\n`it`\n===\n", "my-doc").title, "Set up it");
    }

    #[test]
    fn anchor_ids_agree_with_heading_ids() {
        let source = "# Setup\n\n## Setup\n\n<h2>Setup</h2>\n\n## Setup\n\n\
                      <h2 id=\"custom\">Other</h2>\n\n## ![alt](i.png) Logo\n";
        let doc = chunk(source, "doc");
        // The raw HTML headings start no section, but the one without an id
        // takes `setup-2`.
        assert_eq!(
            slugs(&doc),
            [
                Some("setup"),
                Some("setup-1"),
                Some("setup-3"),
                Some("-logo")
            ]
        );
        let ids: Vec<String> = slug::heading_ids(source)
            .into_iter()
            .map(|h| h.id)
            .collect();
        for slug in slugs(&doc) {
            assert!(ids.iter().any(|id| Some(id.as_str()) == slug));
        }
        // Their text belongs to the section they are in.
        assert!(doc.sections[1].body.contains("Setup"));
        assert!(doc.sections[2].body.contains("Other"));
    }

    #[test]
    fn front_matter_is_left_out() {
        for source in [
            "---\ntitle: secret\n---\n\nintro\n\n# Real\n\ntext\n",
            "+++\ntitle = \"secret\"\n+++\n\nintro\n\n# Real\n\ntext\n",
        ] {
            let doc = chunk(source, "doc");
            assert_eq!(doc.title, "Real");
            assert!(doc.sections.iter().all(|s| !s.body.contains("secret")));
            assert_eq!(doc.sections[0].line_start, 5);
            assert_eq!(doc.sections[0].body, "intro");
            assert_aligned(source, &["intro", "text"]);
        }
        // Nothing but front matter leaves nothing to index.
        assert_eq!(chunk("---\na: b\n---\n", "doc").sections, []);
    }

    #[test]
    fn headings_in_code_fences_start_no_section() {
        let source = "# T\n\n```sh\n# comment\nrun it\n```\n\nafter\n";
        let doc = chunk(source, "doc");
        assert_eq!(doc.sections.len(), 1);
        assert_eq!(doc.sections[0].body, "\n\n\n# comment\nrun it\n\n\nafter");
        assert_aligned(source, &["# comment", "run it", "after"]);
    }

    #[test]
    fn lines_match_the_source_after_inline_syntax() {
        assert_aligned(
            "# Title\n\nA [link\ntext](https://example.com/long) and *emph\nasis* here.\n\n\
             - item one\n- **item** two\n  continued\n\n> quoted\n> second\n\n\
             | a | b |\n|---|---|\n| cell | other |\n\n![alt words](i.png)\n\n---\n\n\
             ~~~\nfenced\n\nmore fenced\n~~~\n\n    indented code\n\nlast  \nbreak\n",
            &[
                "text",
                "asis",
                "item one",
                "continued",
                "quoted",
                "second",
                "cell",
                "alt words",
                "fenced",
                "more fenced",
                "indented code",
                "last",
                "break",
            ],
        );
    }

    #[test]
    fn lines_match_inside_multi_line_code_spans_and_containers() {
        assert_aligned(
            "a `code span\n  over lines` tail\n\n> b `quoted\n> wrapped` end\n\n\
             - x\n\n  ```\n  fenced item\n\tsecond\n  ```\n\n  done\n",
            &[
                "code span",
                "over lines",
                "tail",
                "wrapped",
                "end",
                "fenced item",
                "second",
                "done",
            ],
        );
    }

    #[test]
    fn lines_match_with_other_line_endings_and_a_bom() {
        let source =
            "\u{feff}# Title\r\n\r\none\r\ntwo\r\n\r\n```\r\ncode\r\nmore\r\n```\r\nend\r\n";
        assert_eq!(chunk(source, "doc").title, "Title");
        assert_aligned(source, &["one", "two", "code", "more", "end"]);
        let doc = chunk("# T\r\rone\rtwo\r", "doc");
        assert_eq!((line_of(&doc, "one"), line_of(&doc, "two")), (3, 4));
    }

    #[test]
    fn a_line_break_written_as_an_entity_adds_no_line() {
        assert_aligned("a&#10;b\nsecond\n", &["second"]);
    }

    #[test]
    fn unicode_offsets() {
        let source = "# Café ☕\n\nüñí 日本語\n\n## Naïve 🦀\n\nemoji 🦀 crab\n";
        let doc = chunk(source, "doc");
        assert_eq!(doc.title, "Café ☕");
        assert_eq!(headings(&doc), ["", "Naïve 🦀"]);
        assert_eq!(slugs(&doc), [Some("café-"), Some("naïve-")]);
        assert_aligned(source, &["日本語", "crab"]);
        // Decomposed accents are composed.
        let doc = chunk("# Cafe\u{301}\n\nre\u{301}sume\u{301}\n", "doc");
        assert_eq!(doc.title, "Café");
        assert_eq!(doc.sections[0].body, "\n\nrésumé");
    }

    #[test]
    fn cells_and_br_separate_words() {
        let doc = chunk(
            "| ab | cd |\n|---|---|\n| ef | gh |\n\nx<br>y b*ol*d\n",
            "d",
        );
        assert_eq!(doc.sections[0].body, "ab cd\n\nef gh\n\nx y bold");
    }

    #[test]
    fn html_blocks_keep_only_their_text() {
        let source = "<div title=\"a > b\"\n  class=\"c\">\nshown 1 < 2\n<!-- hidden\nstill --> after\n</div>\n";
        let doc = chunk(source, "doc");
        let body = &doc.sections[0].body;
        for hidden in ["class", "title", "hidden", "still", "div"] {
            assert!(!body.contains(hidden), "{body:?}");
        }
        assert!(body.contains("1 < 2"));
        assert_aligned(source, &["shown", "after"]);
    }

    #[test]
    fn character_references_in_html_blocks_are_decoded() {
        let source = "<div>\n<h2>Caf&eacute;</h2>\na&#10;b &lt;kept&gt;\nlast\n</div>\n";
        let doc = chunk(source, "doc");
        let body = &doc.sections[0].body;
        assert!(
            body.contains("Café") && body.contains("a b <kept>"),
            "{body:?}"
        );
        assert_aligned(source, &["last"]);
    }

    #[test]
    fn section_line_ranges() {
        let doc = chunk(
            "intro\n\n# T\n\ntext\n\n> ## Quoted\n> q\n\n## Last\n\n```\nx\n```\n\n",
            "doc",
        );
        let ranges: Vec<_> = doc
            .sections
            .iter()
            .map(|s| (s.line_start, s.line_end))
            .collect();
        assert_eq!(ranges, [(1, 1), (3, 5), (7, 8), (10, 14)]);
        assert_eq!(doc.line_count, 15);
    }

    #[test]
    fn a_heading_with_nothing_under_it_is_a_section() {
        let doc = chunk("# T\n## Empty\n## Next\n", "doc");
        assert_eq!(headings(&doc), ["", "Empty", "Next"]);
        assert_eq!(doc.sections[1].body, "");
        assert_eq!(
            (doc.sections[1].line_start, doc.sections[1].line_end),
            (2, 2)
        );
    }

    #[test]
    fn empty_documents_have_no_sections() {
        for source in ["", "\n\n", "\u{feff}"] {
            let doc = chunk(source, "name");
            assert_eq!((doc.title.as_str(), doc.sections.len()), ("name", 0));
        }
    }

    #[test]
    fn oversized_sections_split_on_paragraphs() {
        let paragraph =
            |i: usize| format!("p{i}start {}\nsecond line p{i}end\n\n", "word ".repeat(200));
        let source = format!(
            "# T\n\n## Big\n\n{}## Small\n\nend\n",
            (0..10).map(paragraph).collect::<String>()
        );
        let doc = chunk(&source, "doc");
        let big: Vec<_> = doc.sections.iter().filter(|s| s.heading == "Big").collect();
        assert!(big.len() >= 3, "{}", big.len());
        for (i, s) in big.iter().enumerate() {
            assert!(s.body.len() <= MAX_BODY_BYTES);
            assert_eq!(s.heading_slug.as_deref(), Some("big"));
            assert!(s.body.trim_start().starts_with('p'), "whole paragraphs");
            assert!(s.body.ends_with("end"), "whole paragraphs");
            assert!(s.line_start <= s.line_end);
            if i > 0 {
                assert!(big[i - 1].line_end < s.line_start);
            }
        }
        for i in 0..10 {
            assert_aligned(&source, &[&format!("p{i}start"), &format!("p{i}end")]);
        }
        assert_aligned(&source, &["Small"][..0]);
    }

    #[test]
    fn oversized_paragraphs_split_on_lines_then_words_then_characters() {
        // One paragraph of many lines.
        let source: String = (0..400)
            .map(|i| format!("line{i:03} filler text\n"))
            .collect();
        let doc = chunk(&source, "doc");
        assert!(doc.sections.len() > 1);
        assert!(doc.sections.iter().all(|s| s.body.starts_with("line")));
        assert_aligned(&source, &["line000", "line250", "line399"]);

        // One line of many words: every piece is on that line.
        let doc = chunk(&format!("# T\n\n{}", "wörd ".repeat(3000)), "doc");
        assert!(doc.sections.len() > 1);
        for s in &doc.sections[1..] {
            assert_eq!((s.line_start, s.line_end), (3, 3));
        }
        for s in &doc.sections {
            assert!(s.body.len() <= MAX_BODY_BYTES);
            assert!(s.body.split_whitespace().all(|w| w == "wörd"));
        }

        // No spaces at all, with characters across the limit.
        let text = "語".repeat(5000);
        let doc = chunk(&text, "doc");
        let joined: String = doc.sections.iter().map(|s| s.body.as_str()).collect();
        assert_eq!(joined, text);
    }

    #[test]
    fn hashes_ignore_position_but_not_title_heading_or_text() {
        let hash = |source: &str| chunk(source, "doc").sections.last().unwrap().hash.clone();
        let base = hash("# T\n\n## S\n\nsome text\n");
        assert_eq!(base.len(), 64);
        assert_eq!(base, hash("# T\n\nmore\n\nlines\n\n## S\n\n\nsome\ntext\n"));
        assert_ne!(base, hash("# U\n\n## S\n\nsome text\n"));
        assert_ne!(base, hash("# T\n\n## R\n\nsome text\n"));
        assert_ne!(base, hash("# T\n\n## S\n\nother text\n"));
    }
}
