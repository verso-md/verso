//! Heading anchor IDs.
//!
//! One slug rule shared by the hosted reader view and
//! `verso validate` (verso-cli), so a `[text](#fragment)` link that validates
//! is one that resolves in the reader. The rule is github-slugger's, which
//! the SPA uses through rehype-slug.

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

/// Parser options the reader view renders with. Heading IDs depend on which
/// constructs parse as headings, so anything that computes IDs must parse the
/// same way. YAML (`---`) and TOML (`+++`) front matter are metadata blocks,
/// as in the SPA (remark-frontmatter), rather than a rule followed by a
/// setext heading.
pub fn reader_options() -> Options {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_GFM);
    opts.insert(Options::ENABLE_YAML_STYLE_METADATA_BLOCKS);
    opts.insert(Options::ENABLE_PLUSES_DELIMITED_METADATA_BLOCKS);
    opts
}

/// github-slugger's slug rule (the SPA uses it via rehype-slug): lowercase,
/// drop every character that isn't a letter, mark, decimal or letter number,
/// connector punctuation (`_`), `-` or space, then turn each space into `-`.
/// Spaces either side of dropped punctuation each become a dash, so
/// `C++ & Rust` is `c--rust`, as on GitHub. A heading of nothing but symbols
/// slugifies to the empty string.
pub fn slugify(text: &str) -> String {
    static DROP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^\p{L}\p{M}\p{Nd}\p{Nl}\p{Pc}\- ]").expect("valid regex"));
    // Lowercase the whole string before filtering, as github-slugger does:
    // that handles final sigma, and lowercasing can produce marks (`İ`).
    DROP.replace_all(&text.to_lowercase(), "").replace(' ', "-")
}

/// Assigns unique heading IDs in document order.
///
/// A repeated slug gets `-1`, `-2`, … appended, and a suffixed ID that
/// collides with a heading literally named that way keeps counting, the same
/// way github-slugger does: `A`, `A`, `A 1` become `a`, `a-1`, `a-1-1`.
#[derive(Debug, Default)]
pub struct Slugger {
    seen: HashMap<String, u32>,
}

impl Slugger {
    pub fn new() -> Self {
        Self::default()
    }

    /// The ID for the next heading with this text. Empty for the first
    /// heading that slugifies to nothing; later ones get `-1`, `-2`, ….
    pub fn slug(&mut self, text: &str) -> String {
        let base = slugify(text);
        let mut result = base.clone();
        while self.seen.contains_key(&result) {
            let n = self.seen.get_mut(&base).expect("base slug was recorded");
            *n += 1;
            result = format!("{}-{}", base, n);
        }
        self.seen.insert(result.clone(), 0);
        result
    }
}

/// A heading's anchor ID and the byte offset where the heading starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadingId {
    pub start: usize,
    pub id: String,
}

/// Collects the text a heading's ID is computed from, the way the SPA reads
/// it (the text content of the rendered `<h1>`): text and inline code count,
/// line breaks and image alt text don't. Feed it every event between a
/// heading's start and end.
#[derive(Debug, Default)]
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
            _ => {}
        }
    }

    fn as_str(&self) -> &str {
        &self.text
    }
}

/// Every heading's anchor ID, in document order, as the SPA assigns them.
///
/// Headings written as raw HTML blocks (`<h2 id="custom">…</h2>`) count
/// too, because the SPA renders them (rehype-raw) and keeps their `id`. As in
/// rehype-slug, an explicit `id` is used as-is and doesn't advance the
/// duplicate counter; a raw heading without one is slugged from its text.
/// Raw HTML inside a paragraph isn't scanned.
pub fn heading_ids(markdown: &str) -> Vec<HeadingId> {
    let mut out = Vec::new();
    let mut slugger = Slugger::new();
    let mut current: Option<(usize, HeadingText)> = None;
    let mut html: Option<HtmlBlock> = None;
    for (event, range) in Parser::new_ext(markdown, reader_options()).into_offset_iter() {
        match &event {
            Event::Start(Tag::Heading { .. }) => {
                current = Some((range.start, HeadingText::default()));
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((start, text)) = current.take() {
                    out.push(HeadingId {
                        start,
                        id: slugger.slug(text.as_str()),
                    });
                }
            }
            Event::Start(Tag::HtmlBlock) => html = Some(HtmlBlock::default()),
            Event::Html(chunk) => {
                if let Some(block) = html.as_mut() {
                    block.push(chunk, range.start, markdown.get(range) == Some(&**chunk));
                }
            }
            Event::End(TagEnd::HtmlBlock) => {
                if let Some(block) = html.take() {
                    html_heading_ids(&block, markdown, &mut slugger, &mut out);
                }
            }
            _ => {
                if let Some((_, text)) = current.as_mut() {
                    text.push(&event);
                }
            }
        }
    }
    out
}

/// A raw HTML block's text, joined from its chunks (one per line). Inside a
/// block quote or list the chunks leave out the container prefix (`> `), so
/// buffer offsets aren't source offsets; `chunks` maps them back.
#[derive(Default)]
struct HtmlBlock {
    buf: String,
    /// `(buffer offset, source offset, chunk is verbatim source)` per chunk.
    chunks: Vec<(usize, usize, bool)>,
}

impl HtmlBlock {
    fn push(&mut self, chunk: &str, source_start: usize, verbatim: bool) {
        self.chunks.push((self.buf.len(), source_start, verbatim));
        self.buf.push_str(chunk);
    }

    /// The source byte offset of buffer offset `pos`, always on a char
    /// boundary of `markdown`.
    fn source_offset(&self, pos: usize, markdown: &str) -> usize {
        let i = self
            .chunks
            .partition_point(|&(b, _, _)| b <= pos)
            .saturating_sub(1);
        let Some(&(buf_start, src_start, verbatim)) = self.chunks.get(i) else {
            return 0;
        };
        // A chunk that isn't the source verbatim (tab expansion inside a
        // container) maps to its own start rather than a guessed offset.
        let mut at = if verbatim {
            src_start + (pos - buf_start)
        } else {
            src_start
        };
        at = at.min(markdown.len());
        while !markdown.is_char_boundary(at) {
            at -= 1;
        }
        at
    }
}

/// IDs of the `<h1>`–`<h6>` elements in one raw HTML block.
fn html_heading_ids(
    block: &HtmlBlock,
    markdown: &str,
    slugger: &mut Slugger,
    out: &mut Vec<HeadingId>,
) {
    // The regex crate has no backreferences, so `</h\d>` closes any level;
    // nested headings aren't valid HTML anyway.
    static HEADING: LazyLock<Regex> = LazyLock::new(|| {
        // Quoted attribute values may contain `>`.
        Regex::new(r#"(?is)<h[1-6]((?:\s(?:[^>"']|"[^"]*"|'[^']*')*)?)>(.*?)</h[1-6]\s*>"#)
            .expect("valid regex")
    });
    // One attribute per match, consumed left to right, so an `id=` inside
    // another attribute's quoted value (`title="see id=x"`) is never read
    // as the id.
    static ATTR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"([^\s"'=/>]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?"#)
            .expect("valid regex")
    });
    // Content the browser doesn't parse as elements: comments (often a
    // commented-out draft section) and raw-text elements. Blanked to spaces
    // of the same length for finding headings, so match offsets still index
    // the unmasked text. An unclosed comment runs to the end of the block,
    // as in HTML.
    static INERT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?is)<!--.*?(?:-->|\z)|<script\b.*?(?:</script\s*>|\z)|<style\b.*?(?:</style\s*>|\z)|<textarea\b.*?(?:</textarea\s*>|\z)",
        )
        .expect("valid regex")
    });
    static COMMENT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)<!--.*?(?:-->|\z)").expect("valid regex"));
    static TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"<(?:[^>"']|"[^"]*"|'[^']*')*>"#).expect("valid regex"));
    let raw = block.buf.as_str();
    // Then blank the inside of every quoted attribute value (keeping the
    // quotes), so markup written in one, `<div title="<h2>x</h2>">`, isn't
    // read as an element. Same-length replacements keep offsets aligned.
    static START_TAG: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"<[A-Za-z](?:[^>"']|"[^"]*"|'[^']*')*>"#).expect("valid regex")
    });
    static QUOTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#""[^"]*"|'[^']*'"#).expect("valid regex"));
    let masked = INERT.replace_all(raw, |c: &regex::Captures| " ".repeat(c[0].len()));
    let masked = START_TAG.replace_all(&masked, |t: &regex::Captures| {
        QUOTED
            .replace_all(&t[0], |q: &regex::Captures| {
                let v = &q[0];
                format!("{0}{1}{0}", &v[..1], " ".repeat(v.len() - 2))
            })
            .into_owned()
    });
    for caps in HEADING.captures_iter(&masked) {
        let start = block.source_offset(caps.get(0).expect("whole match").start(), markdown);
        // Every capture boundary sits on a character the mask left alone
        // (`<h`, `>`, `</h`), so the same ranges slice the unmasked text.
        // Attributes and text come from there: a comment inside a heading is
        // dropped from its text, not turned into spaces.
        let attrs = &raw[caps.get(1).expect("group 1").range()];
        let inner = &raw[caps.get(2).expect("group 2").range()];
        let explicit = ATTR
            .captures_iter(attrs)
            .find(|a| a[1].eq_ignore_ascii_case("id"))
            .and_then(|a| a.get(2).or_else(|| a.get(3)).or_else(|| a.get(4)));
        let id = match explicit {
            Some(v) if !v.as_str().is_empty() => decode_entities(v.as_str()),
            _ => {
                let text = COMMENT.replace_all(inner, "");
                slugger.slug(&decode_entities(&TAG.replace_all(&text, "")))
            }
        };
        out.push(HeadingId { start, id });
    }
}

/// Decode HTML character references the way the SPA's HTML parser does,
/// with the full HTML5 named-entity table plus numeric references.
///
/// The table comes from pulldown-cmark, which CommonMark requires to decode
/// every HTML5 entity in text: each line goes through the parser as a
/// one-paragraph document with every other Markdown construct escaped. A
/// sentinel letter at each end keeps leading and trailing spaces, which the
/// slug counts, from being trimmed. One gap: parse5 also decodes the legacy
/// entities written without a semicolon (`&copy`); this leaves those as
/// written.
pub fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(decode_line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn decode_line(line: &str) -> String {
    let mut src = String::with_capacity(line.len() * 2 + 2);
    src.push('a');
    let mut prev_amp = false;
    for ch in line.chars() {
        // Leave `&`, `;` and the `#` of `&#` as written so references still
        // parse; backslash-escape all other punctuation so nothing else does.
        let keep = ch == '&' || ch == ';' || (ch == '#' && prev_amp);
        if ch.is_ascii_punctuation() && !keep {
            src.push('\\');
        }
        src.push(ch);
        prev_amp = ch == '&';
    }
    src.push('a');
    let mut out = String::with_capacity(line.len() + 2);
    for event in Parser::new_ext(&src, Options::empty()) {
        if let Event::Text(t) = event {
            out.push_str(&t);
        }
    }
    // Drop the sentinels (both ASCII, so these are char boundaries).
    out.get(1..out.len().saturating_sub(1))
        .unwrap_or_default()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(md: &str) -> Vec<String> {
        heading_ids(md).into_iter().map(|h| h.id).collect()
    }

    #[test]
    fn slugify_matches_github_style() {
        assert_eq!(slugify("Hello, World!"), "hello-world");
        assert_eq!(slugify("What's up?"), "whats-up");
        // github-slugger keeps every space (pulldown-cmark already trims a
        // heading's own surrounding whitespace).
        assert_eq!(slugify("  Trim  Me  "), "--trim--me--");
        assert_eq!(slugify("ünicode Heading"), "ünicode-heading");
    }

    #[test]
    fn duplicates_get_numeric_suffixes() {
        assert_eq!(
            ids("# Setup\n\n## Setup\n\n### Setup\n"),
            ["setup", "setup-1", "setup-2"]
        );
    }

    #[test]
    fn suffix_collision_keeps_counting() {
        // github-slugger: a heading literally named "A 1" after two "A"s
        // must not reuse "a-1".
        assert_eq!(ids("# A\n# A\n# A 1\n"), ["a", "a-1", "a-1-1"]);
        assert_eq!(ids("# A 1\n# A\n# A\n"), ["a-1", "a", "a-2"]);
    }

    #[test]
    fn empty_headings_count_like_github_slugger() {
        assert_eq!(ids("# 🦀\n\n# !!!\n\n# 🦀\n"), ["", "-1", "-2"]);
    }

    #[test]
    fn keeps_the_unicode_categories_github_slugger_keeps() {
        // Letters, marks, decimal and letter numbers, connector punctuation.
        assert_eq!(
            slugify("aªʰα٠५Ⅻ‿_\u{301}\u{94d}\u{93f}b"),
            "aªʰα٠५ⅻ‿_\u{301}\u{94d}\u{93f}b"
        );
        // Other numbers, symbols, other punctuation, format chars, NBSP.
        assert_eq!(slugify("a①½²$€^©☕·\u{ad}\u{200d}\u{a0}–「b"), "ab");
        assert_eq!(slugify("① x"), "-x");
        assert_eq!(slugify("İ"), "i\u{307}");
        assert_eq!(slugify("ΟΔΟΣ"), "οδος");
    }

    #[test]
    fn same_cases_as_the_ui_parity_test() {
        // ui/src/lib/markdown.test.ts, "heading ids agree with verso-core".
        // The space and raw-HTML cases are in their own tests below.
        assert_eq!(
            ids("# ① x\n\n# Café ☕ ½\n\n# Ⅻ ५\n"),
            ["-x", "café--", "ⅻ-५"]
        );
        assert_eq!(
            ids("# C++ & Rust\n\n# Foo — Bar\n\n# v1.0 release\n"),
            ["c--rust", "foo--bar", "v10-release"]
        );
    }

    #[test]
    fn space_runs_are_kept() {
        assert_eq!(slugify("a  b"), "a--b");
        assert_eq!(ids("# x ![i](i.png) y\n"), ["x--y"]);
    }

    #[test]
    fn raw_html_headings_count() {
        // Same document as the UI parity test: an explicit id is used as-is
        // and doesn't take a slot in the counter; one without is slugged.
        let md = "<h2 id=\"custom\">Setup</h2>\n\n# Setup\n\n<h2>Setup</h2>\n\n\
                  <H3 class=x id='q'>Q</H3>\n\n<div>\n<h4>Fish &amp; <em>Chips</em></h4>\n</div>\n\n\
                  # custom\n";
        assert_eq!(
            ids(md),
            ["custom", "setup", "setup-1", "q", "fish--chips", "custom"]
        );
        assert_eq!(heading_ids(md)[0].start, 0);
    }

    #[test]
    fn headings_in_html_comments_and_raw_text_are_not_headings() {
        assert_eq!(ids("<!-- <h2>Setup</h2> -->\n\n# Setup\n"), ["setup"]);
        assert_eq!(
            ids("<!--\n<h2 id=\"old\">Old</h2>\n-->\n\n# New\n"),
            ["new"]
        );
        // Unclosed: the HTML block, and the comment, run to the end of the
        // document, swallowing the Markdown heading too (as in the SPA).
        assert_eq!(ids("<!-- <h2>Draft</h2>\n\n# Real\n"), Vec::<String>::new());
        assert_eq!(
            ids("<script>\nlet s = '<h2>x</h2>';\n</script>\n\n<style>\n/* <h3>y</h3> */\n</style>\n"),
            Vec::<String>::new()
        );
        // A heading after a comment in the same block keeps its offset.
        let md = "<div><!-- c --><h2>After</h2></div>\n";
        let h = &heading_ids(md)[0];
        assert_eq!(h.id, "after");
        assert_eq!(h.start, md.find("<h2").unwrap());
    }

    #[test]
    fn heading_markup_inside_an_attribute_value_is_not_a_heading() {
        // SPA: only the real heading exists, and it isn't bumped to ghost-1.
        assert_eq!(
            ids("<div title=\"<h2>Ghost</h2>\">Body</div>\n\n# Ghost\n"),
            ["ghost"]
        );
        assert_eq!(
            ids("<p data-x='<h3 id=\"q\">Q</h3>'>x</p>\n"),
            Vec::<String>::new()
        );
        // The heading's own quoted attributes still work.
        assert_eq!(ids("<h2 title=\"a>b\" id=\"x\">T</h2>\n"), ["x"]);
    }

    #[test]
    fn comment_inside_a_raw_heading_is_not_text() {
        // SPA: "ab" (a comment is not text), not "a--------b".
        assert_eq!(ids("<h2>A<!--x-->B</h2>\n"), ["ab"]);
    }

    #[test]
    fn raw_heading_offsets_in_containers_are_source_offsets() {
        // The chunks drop the `> ` prefixes, so a buffer offset would land
        // inside the euro sign here.
        for md in [
            "> <div>\n> €<h2>X</h2>\n> </div>\n",
            "- <div>\n  €€<h2>X</h2>\n  </div>\n",
            "> > <div>\n> > ééé<h2 id=\"y\">Y</h2>\n",
        ] {
            let h = heading_ids(md);
            assert_eq!(h.len(), 1, "{md:?}");
            assert_eq!(h[0].start, md.find("<h2").unwrap(), "{md:?}");
        }
    }

    #[test]
    fn id_inside_another_attribute_value_is_not_the_id() {
        assert_eq!(ids("<h2 title=\"see id=x\">Real</h2>\n"), ["real"]);
        assert_eq!(ids("<h2 data-x='id=y' ID=\"z\">Real</h2>\n"), ["z"]);
        assert_eq!(ids("<h2 hidden id=bare>Real</h2>\n"), ["bare"]);
    }

    #[test]
    fn raw_html_in_a_paragraph_is_not_a_heading() {
        assert_eq!(ids("text <h2 id=\"x\">y</h2>\n"), Vec::<String>::new());
    }

    #[test]
    fn entities_decode() {
        assert_eq!(
            decode_entities("a&amp;b&#233;&#x41;&nbsp;&bogus;"),
            "a&béA\u{a0}&bogus;"
        );
        // The full HTML5 table, not just the XML five.
        assert_eq!(decode_entities("Caf&eacute; &mdash; &hellip;"), "Café — …");
        // Markdown syntax and surrounding/repeated spaces stay as written.
        assert_eq!(
            decode_entities("  *a* _b_ `c` [d](e) <f> \\g # h &amp;  "),
            "  *a* _b_ `c` [d](e) <f> \\g # h &  "
        );
        assert_eq!(decode_entities("x&amp;\n    y"), "x&\n    y");
        // No semicolon: left alone (parse5 would decode legacy ones).
        assert_eq!(decode_entities("&copy 2026"), "&copy 2026");
    }

    #[test]
    fn named_entities_in_raw_html_headings() {
        // SPA (parse5 via rehype-raw): café, foo--bar.
        assert_eq!(
            ids("<h2>Caf&eacute;</h2>\n\n<h2>Foo &mdash; Bar</h2>\n"),
            ["café", "foo--bar"]
        );
        // Spaces and line breaks inside survive decoding as in the SPA.
        assert_eq!(ids("<h2> x&amp;  *y* &hellip;z </h2>\n"), ["-x--y-z-"]);
        assert_eq!(ids("<h2>a\n  b &copy;</h2>\n"), ["a--b-"]);
    }

    #[test]
    fn gt_inside_a_quoted_attribute_value() {
        assert_eq!(ids("<h2 title=\"a>b\" id=\"x\">T</h2>\n"), ["x"]);
        assert_eq!(ids("<h2>A <span title='>'>B</span></h2>\n"), ["a-b"]);
    }

    #[test]
    fn inline_code_and_wrapped_setext_text_count() {
        assert_eq!(ids("# The `verso` CLI\n"), ["the-verso-cli"]);
        // A wrapped setext heading's line break contributes nothing, as in
        // the SPA, where the newline is a control character github-slugger
        // strips.
        assert_eq!(ids("Two\nlines\n===\n"), ["twolines"]);
    }

    #[test]
    fn spaces_around_dropped_punctuation_each_become_a_dash() {
        assert_eq!(slugify("C++ & Rust"), "c--rust");
        assert_eq!(slugify("Foo — Bar"), "foo--bar");
        assert_eq!(slugify("🦀 Rust"), "-rust");
        assert_eq!(slugify("v1.0 release"), "v10-release");
    }

    #[test]
    fn image_alt_text_is_not_part_of_the_id() {
        // The space after the image stays, as in the SPA.
        assert_eq!(ids("# ![logo](l.png) Verso\n"), ["-verso"]);
    }

    #[test]
    fn front_matter_is_not_a_heading() {
        assert_eq!(ids("---\ntitle: x\n---\n\n# Real\n"), ["real"]);
        assert_eq!(ids("+++\ntitle = 1\n+++\n\n# Real\n"), ["real"]);
    }

    #[test]
    fn headings_inside_code_blocks_are_not_headings() {
        assert_eq!(ids("```\n# not a heading\n```\n\n# Real\n"), ["real"]);
    }

    #[test]
    fn heading_start_is_the_byte_offset() {
        let md = "intro\n\n# Title\n";
        assert_eq!(heading_ids(md)[0].start, md.find('#').unwrap());
    }
}
