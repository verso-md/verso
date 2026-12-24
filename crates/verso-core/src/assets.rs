//! Finds the images and other media that a document shows from its own files,
//! which a revision records as assets (spec §23.3).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use percent_encoding::percent_decode_str;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

use crate::blocks::front_matter_end;
use crate::html::start_tags;
use crate::objects::validate_asset_path;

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
    // Those of the reader that change where images are.
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES;
    let body = front_matter_end(markdown);

    let mut found = References::default();
    // How many images the parser is in: only the alt text of an image is shown
    // of what is in its brackets.
    let mut depth = 0usize;
    // The lines of an HTML block, without the markers of quotes and lists they
    // are in, and where each starts here and in `markdown`.
    let mut html = String::new();
    let mut lines: Vec<(usize, usize)> = Vec::new();
    for (event, range) in Parser::new_ext(&markdown[body..], options).into_offset_iter() {
        let start = body + range.start;
        match event {
            Event::Start(Tag::Image { dest_url, .. }) => {
                if depth == 0 {
                    found.add(&dest_url, start, true);
                }
                depth += 1;
            }
            Event::End(TagEnd::Image) => depth -= 1,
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

impl References {
    /// Whether the document shows the file recorded as `path`.
    pub fn contains(&self, path: &str) -> bool {
        self.paths.contains_key(path)
    }

    /// Each file that the document shows, by path.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Reference)> {
        self.paths.iter().map(|(path, at)| (path.as_str(), at))
    }

    /// The files in `dirs` and the directories below, which are what a commit
    /// records if `dirs` are the document's assets directories.
    pub fn within<'a>(&'a self, dirs: &[String]) -> impl Iterator<Item = (&'a str, &'a Reference)> {
        let dirs = dir_names(dirs);
        self.iter().filter(move |(path, _)| is_within(path, &dirs))
    }

    /// Paths that start with one of `dirs`, but that no revision can record,
    /// such as `assets/../a.png` (spec §23.9).
    pub fn refused_within<'a>(&'a self, dirs: &[String]) -> impl Iterator<Item = &'a str> {
        let dirs = dir_names(dirs);
        let refused = self.refused.iter().map(String::as_str);
        refused.filter(move |path| is_within(path, &dirs))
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
    let segments: Vec<&str> = decoded.split('/').filter(|s| *s != ".").collect();
    let path = segments.join("/");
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

/// `dirs` as they are spelled in a path that [`local_path`] returns.
fn dir_names(dirs: &[String]) -> HashSet<String> {
    let name = |dir: &String| {
        let segments = dir.split('/').filter(|s| !s.is_empty() && *s != ".");
        segments.collect::<Vec<_>>().join("/")
    };
    dirs.iter()
        .map(name)
        .filter(|dir| !dir.is_empty())
        .collect()
}

fn is_within(path: &str, dirs: &HashSet<String>) -> bool {
    path.match_indices('/')
        .any(|(end, _)| end + 1 < path.len() && dirs.contains(&path[..end]))
}
