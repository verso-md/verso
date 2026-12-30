//! Finds the images and other media that a document shows from its own files,
//! which a revision records as assets (spec §23.3).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use percent_encoding::percent_decode_str;
use pulldown_cmark::{Event, LinkType, OffsetIter, Options, Parser, Tag, TagEnd};

use crate::blocks::front_matter_end;
use crate::html::start_tags;
use crate::objects::{validate_asset_path, AssetEntry};

/// The files that a document shows. See [`references`].
#[derive(Debug, Default)]
pub struct References {
    paths: BTreeMap<String, Reference>,
    refused: BTreeSet<String>,
}

/// How a document refers to a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reference {
    /// Byte offset of the first reference: of its `![`, or the tag's `<`.
    pub offset: usize,
    /// Whether it is shown as an image, and not only as video or audio.
    pub is_image: bool,
}

/// Find the files that `markdown` shows, wherever they are. This is the only
/// definition of what a document refers to: whatever records, reports or keeps
/// assets has to ask it, or two replicas could record different revisions.
///
/// The paths are as a revision records them, relative to the document's
/// directory. `markdown` is the canonical text of the revision.
pub fn references(markdown: &str) -> References {
    let body = front_matter_end(markdown);
    let source = Source::new(&markdown[body..]);

    let mut found = References::default();
    // The definitions seen in a reference. Reading an address once keeps many
    // references to a long one fast.
    let mut used = HashSet::new();
    // How many images the parser is in: only the alt text of an image is shown
    // of what is in its brackets.
    let mut depth = 0usize;
    // Where the table cell ends that the parser is in.
    let mut cell_end = None;
    // The lines of an HTML block, without the markers of quotes and lists they
    // are in, and where each starts here and in `markdown`.
    let mut html = String::new();
    let mut lines: Vec<(usize, usize)> = Vec::new();
    for (event, range) in Parser::new_ext(&source.text, OPTIONS).into_offset_iter() {
        // `None` in the added definitions, which have no events of their own.
        let Some(start) = range.start.checked_sub(source.added) else {
            continue;
        };
        let start = body + start;
        match event {
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                id,
                ..
            }) => {
                // The parser takes `![a][^1]` for an image and a footnote.
                // But a label follows, so by CommonMark it isn't an image.
                let after = &source.text[range.end..cell_end.unwrap_or(source.text.len())];
                let is_shown =
                    link_type != LinkType::Shortcut || !starts_with_footnote_label(after);
                if depth == 0 && is_shown {
                    // The label is empty if the image has an address of its own.
                    match source.definitions.reference_definitions().get(&id) {
                        Some(definition) if used.insert(definition.span.start) => {
                            found.add(&definition.dest, start, true);
                        }
                        Some(_) => {}
                        None => found.add(&dest_url, start, true),
                    }
                }
                depth += 1;
            }
            Event::End(TagEnd::Image) => depth -= 1,
            Event::Start(Tag::TableCell) => cell_end = Some(range.end),
            Event::End(TagEnd::TableCell) => cell_end = None,
            Event::InlineHtml(tag) if depth == 0 => found.add_html(&tag, |_| start),
            Event::Html(line) => {
                lines.push((html.len(), start));
                html.push_str(&line);
            }
            Event::End(TagEnd::HtmlBlock) => {
                found.add_html(&html, |at| {
                    let line = lines.partition_point(|(from, _)| *from <= at) - 1;
                    lines[line].1 + at - lines[line].0
                });
                html.clear();
                lines.clear();
            }
            _ => {}
        }
    }
    found
}

/// The extensions of the reader that change where images are.
const OPTIONS: Options = Options::ENABLE_TABLES
    .union(Options::ENABLE_STRIKETHROUGH)
    .union(Options::ENABLE_TASKLISTS)
    .union(Options::ENABLE_FOOTNOTES);

/// A document's text, changed so that the parser finds every image in it. As it
/// is, the parser misses two kinds:
///
/// - Images by reference, once the addresses it has copied to references are
///   longer than the document (and than 100 kB). So `text` starts with a
///   definition without an address for each label. The first definition of a
///   label counts, and `definitions` has the addresses.
/// - An image with a footnote reference in its description, such as
///   `![Figure 1[^1]](a.png)`. A reference is plain text if there is no such
///   footnote, so the footnotes in `text` have other labels.
struct Source<'a> {
    text: String,
    /// How many bytes come before the document's own text, which has as many
    /// bytes as before.
    added: usize,
    definitions: OffsetIter<'a>,
}

impl<'a> Source<'a> {
    fn new(markdown: &'a str) -> Self {
        let mut definitions = Parser::new_ext(markdown, OPTIONS).into_offset_iter();
        let mut footnotes = Vec::new();
        if markdown.contains("[^") {
            for (event, range) in definitions.by_ref() {
                if let Event::Start(Tag::FootnoteDefinition(_)) = event {
                    footnotes.push(range.start + "[^".len());
                }
            }
        }

        let mut text = String::with_capacity(markdown.len());
        for (label, _) in definitions.reference_definitions().iter() {
            // Nothing can refer to a label with a `^`, and this would be a footnote.
            if !label.starts_with('^') {
                text.extend(["[", label, "]: <>\n"]);
            }
        }
        text.push('\n');
        let added = text.len();
        let mut copied = 0;
        for label in footnotes {
            let end = label + label_len(&markdown[label..]).unwrap_or(0);
            text.push_str(&markdown[copied..label]);
            text.extend(std::iter::repeat_n('\u{1}', end - label));
            copied = end;
        }
        text.push_str(&markdown[copied..]);
        Self {
            text,
            added,
            definitions,
        }
    }
}

/// The length of the footnote label that `text` is in, up to its `]`. It can't go
/// over a line break.
fn label_len(text: &str) -> Option<usize> {
    let mut is_escaped = false;
    let end = text.bytes().position(|b| {
        let is_end = b == b'\n' || matches!(b, b'[' | b']') && !is_escaped;
        is_escaped = b == b'\\' && !is_escaped;
        is_end
    })?;
    text[end..].starts_with(']').then_some(end)
}

fn starts_with_footnote_label(text: &str) -> bool {
    text.strip_prefix("[^").and_then(label_len).is_some()
}

impl References {
    /// Whether the document shows the file that a revision recorded as `path`,
    /// also if that is an old one (see [`without_dot_segments`]).
    pub fn contains(&self, path: &str) -> bool {
        self.paths.contains_key(&drop_dot_segments(path))
    }

    /// Each file that the document shows, by path.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Reference)> {
        self.paths.iter().map(|(path, at)| (path.as_str(), at))
    }

    /// The document's assets, which are what a commit records.
    pub fn within<'a>(
        &'a self,
        scope: &'a Scope,
    ) -> impl Iterator<Item = (&'a str, &'a Reference)> {
        self.iter().filter(|(path, _)| scope.contains(path))
    }

    /// Paths that would be assets, but that no revision can record, such as
    /// `assets/../a.png` (spec §23.9).
    pub fn refused_within<'a>(&'a self, scope: &'a Scope) -> impl Iterator<Item = &'a str> {
        let refused = self.refused.iter().map(String::as_str);
        refused.filter(|path| scope.contains(path))
    }

    fn add(&mut self, url: &str, offset: usize, is_image: bool) {
        let path = match local_path(url) {
            Some(Ok(path)) => path,
            Some(Err(path)) => {
                self.refused.insert(path);
                return;
            }
            None => return,
        };
        let new = Reference { offset, is_image };
        let first = self.paths.entry(path).or_insert(new);
        first.offset = first.offset.min(offset);
        first.is_image |= is_image;
    }

    fn add_html(&mut self, html: &str, offset: impl Fn(usize) -> usize) {
        for tag in start_tags(html) {
            let is_image = tag.is("img");
            if !is_image && !["video", "audio", "source"].iter().any(|name| tag.is(name)) {
                continue;
            }
            let Some(src) = tag.attribute("src") else {
                continue;
            };
            // As browsers read an attribute. In a Markdown destination, renderers
            // encode these characters, so there they are part of the name.
            let src = src.trim_matches(|c: char| c <= ' ');
            let src = src.replace(['\t', '\n', '\r'], "").replace('\\', "/");
            self.add(&src, offset(tag.start), is_image);
        }
    }
}

/// Which of the files that a document shows are its assets (spec §23.3).
#[derive(Debug, Default)]
pub struct Scope {
    /// The assets directories, as [`with_slashes`] spells them. Sorted, and none
    /// is in another.
    dirs: Vec<String>,
    /// The paths of the HEAD revision's assets.
    head: HashSet<String>,
}

impl Scope {
    /// `assets_dirs` are the configured ones. What the HEAD revision records
    /// stays an asset without them: otherwise a changed configuration would drop
    /// files that the document still shows. Its directory doesn't count, as HEAD
    /// can come from someone else.
    pub fn new(assets_dirs: &[String], head_assets: &[AssetEntry]) -> Self {
        let mut dirs: Vec<String> = assets_dirs
            .iter()
            .map(|dir| with_slashes(dir))
            .filter(|dir| !dir.is_empty())
            .collect();
        dirs.sort_unstable();
        dirs.dedup_by(|dir, before| dir.starts_with(before.as_str()));
        let paths = head_assets.iter().map(|asset| asset.path.as_str());
        let head = paths.map(drop_dot_segments).collect();
        Self { dirs, head }
    }

    /// Whether `path`, as [`references`] spells it, is in scope.
    pub fn contains(&self, path: &str) -> bool {
        if self.head.contains(path) {
            return true;
        }
        let path = with_slashes(path);
        // A directory that `path` is in sorts before it, and only others in that
        // directory could come between.
        let after = self.dirs.partition_point(|dir| *dir < path);
        after > 0 && path.starts_with(&self.dirs[after - 1])
    }
}

/// The entries of a revision, with the paths that a new revision has for them.
/// Before v0.1.0, `commit` kept the `.` segments that the text had, as in
/// `assets/./a.png`. Whatever compares an old revision's entries with other
/// paths, or copies them to a new revision, has to do it with these. Otherwise a
/// file that the document still shows is taken for one that it no longer does.
///
/// They are sorted, and each path is there once. If two entries come to have the
/// same path, the one that had it already counts, and else the first by its old path.
///
/// A path that would become absolute or empty, such as `.//a.png`, stays. No text
/// references it.
pub fn without_dot_segments(assets: &[AssetEntry]) -> Vec<AssetEntry> {
    let paths = assets.iter().map(|asset| {
        let path = drop_dot_segments(&asset.path);
        if path.is_empty() || path.starts_with('/') {
            return asset.path.clone();
        }
        path
    });
    let mut entries: Vec<_> = paths.zip(assets).collect();
    entries.sort_by(|(a, old_a), (b, old_b)| {
        (a, *a != old_a.path, &old_a.path).cmp(&(b, *b != old_b.path, &old_b.path))
    });
    entries.dedup_by(|(path, _), (before, _)| path == before);
    let entries = entries.into_iter();
    entries
        .map(|(path, asset)| AssetEntry {
            path,
            ..asset.clone()
        })
        .collect()
}

fn drop_dot_segments(path: &str) -> String {
    let segments: Vec<&str> = path.split('/').filter(|s| *s != ".").collect();
    segments.join("/")
}

/// `path` with a `/` after each segment, without segments that are empty or `.`.
fn with_slashes(path: &str) -> String {
    let segments = path.split('/').filter(|s| !s.is_empty() && *s != ".");
    segments.flat_map(|segment| [segment, "/"]).collect()
}

/// The path that `url` names relative to the document's directory, or the path
/// as an error if no revision can record it. `None` if it names no file there.
fn local_path(url: &str) -> Option<Result<String, String>> {
    let path = url.split(['?', '#']).next()?;
    if has_scheme(path) || path.starts_with("//") {
        return None;
    }
    // The reader has a document's files at the root too.
    let bytes = Cow::from(percent_decode_str(path.strip_prefix('/').unwrap_or(path)));
    let decoded = String::from_utf8_lossy(&bytes);
    let is_utf8 = std::str::from_utf8(&bytes).is_ok();
    let path = drop_dot_segments(&decoded);
    if path.is_empty() {
        return None;
    }
    let is_valid = is_utf8 && validate_asset_path(&path).is_ok();
    Some(if is_valid { Ok(path) } else { Err(path) })
}

fn has_scheme(url: &str) -> bool {
    url.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(markdown: &str) -> Vec<String> {
        references(markdown).paths.into_keys().collect()
    }

    #[test]
    fn labels_of_every_kind_have_no_limit_on_references() {
        // The parser reads the labels again at the start of the text, where most
        // of these begin a block if they aren't read as a label.
        for label in [
            "a", " a b ", "a\nb", "*", "x", "---", "a|b", "`", "<div>", "a\\]b", "\\[", "é", "#",
            "!",
        ] {
            let title = "t".repeat(1000);
            let markdown = format!(
                "{}\n\n[icon]: a.png \"{title}\"\n\n[{label}]: b.png\n\n![c][{label}]\n",
                "![icon] ".repeat(101),
            );
            assert_eq!(paths(&markdown), ["a.png", "b.png"], "{label:?}");
        }
    }

    #[test]
    fn a_label_like_a_footnote_is_no_definition_to_add() {
        // The parser takes both lines for definitions.
        assert_eq!(paths("[a]: b.png\n\t[^c]: d\n\n![a]\n"), ["b.png"]);
    }

    proptest::proptest! {
        #[test]
        fn the_nearest_directory_decides(
            dirs in proptest::collection::vec("(a|b|a-)(/(a|b|a-)){0,3}", 0..6),
            path in "(a|b|a-)(/(a|b|a-)){0,4}",
        ) {
            let is_in = |dir: &String| path.starts_with(&format!("{dir}/"));
            let scope = Scope::new(&dirs, &[]);
            assert_eq!(scope.contains(&path), dirs.iter().any(is_in));
        }
    }

    #[test]
    fn entries_get_the_paths_of_a_new_revision() {
        let entries = |paths: &[(&str, &str)]| -> Vec<AssetEntry> {
            let entry = |(path, hash): &(&str, &str)| AssetEntry {
                path: path.to_string(),
                hash: hash.to_string(),
                size: 0,
            };
            paths.iter().map(entry).collect()
        };
        let old = [
            ("assets/././b.png", "2"),
            ("assets/./a.png", "1"),
            ("assets/./b.png", "3"),
            ("assets/./c%20/.d.png", "4"),
            ("assets/a.png", "5"),
            ("assets//e.png", "6"),
        ];
        let new = [
            ("assets//e.png", "6"),
            ("assets/a.png", "5"),
            ("assets/b.png", "2"),
            ("assets/c%20/.d.png", "4"),
        ];
        assert_eq!(without_dot_segments(&entries(&old)), entries(&new));
        assert_eq!(without_dot_segments(&entries(&new)), entries(&new));
        let not_relative = entries(&[(".", "1"), ("././/a.png", "2"), (".//a.png", "3")]);
        assert_eq!(without_dot_segments(&not_relative), not_relative);

        let refs = references("![a](assets/a.png)\n");
        assert!(refs.contains("./assets/./a.png"));
        let scope = Scope::new(&[], &entries(&[("./a.png", "1")]));
        assert!(scope.contains("a.png") && !scope.contains("b.png"));
    }

    #[test]
    fn long_addresses_and_paths_are_fast() {
        let long = "a/".repeat(50_000);
        let markdown = format!("{}\n\n[a]: {long}x\n", "![a] ".repeat(50_000));
        let refs = references(&markdown);
        assert_eq!(refs.within(&Scope::default()).count(), 0);
        let entry = |path: String| AssetEntry {
            path,
            hash: String::new(),
            size: 0,
        };
        let head: Vec<_> = (0..20_000)
            .map(|i| entry(format!("{i}/{}", &long[..200])))
            .chain([entry(format!("{long}y"))])
            .collect();
        assert_eq!(refs.within(&Scope::new(&[], &head)).count(), 0);
        let dirs: Vec<_> = head.iter().map(|entry| entry.path.clone()).collect();
        let dirs = [dirs, vec![long.clone()]].concat();
        assert_eq!(refs.within(&Scope::new(&dirs, &head)).count(), 1);
    }
}
