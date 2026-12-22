//! V-02: in-document links whose `#fragment` matches no heading.
//!
//! Heading IDs come from `verso_core::slug`, the rule the hosted reader view
//! renders anchors with, so a link that passes here resolves there.

use percent_encoding::percent_decode_str;
use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use std::collections::HashSet;
use verso_core::slug;

/// A fragment link that matches no heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadLink {
    /// 1-based line of the link in the Markdown source.
    pub line: usize,
    /// The fragment as written, without the leading `#`.
    pub fragment: String,
    /// The closest existing heading ID, if one is close enough to be a likely typo.
    pub suggestion: Option<String>,
}

/// Result of scanning one document.
pub struct Report {
    /// Number of fragment-only links checked.
    pub checked: usize,
    pub dead: Vec<DeadLink>,
}

/// Check every fragment-only link (`[text](#id)`, including reference-style
/// links whose definition is `#id`) against the document's heading IDs.
///
/// Links with anything before the `#` (`other.md#x`, URLs) are skipped, and
/// so are a bare `#` and `#top`, which browsers resolve to the top of the page
/// without a matching element. Code spans and code blocks never produce link
/// events, so links written inside them are ignored.
pub fn check(markdown: &str) -> Report {
    let ids: Vec<String> = slug::heading_ids(markdown)
        .into_iter()
        .map(|h| h.id)
        .collect();
    let id_set: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let line_starts = line_starts(markdown);

    let mut checked = 0;
    let mut dead = Vec::new();
    // A link inside an image's description renders as alt text, not as a
    // link, so it can't be followed. A link that wraps an image is checked.
    let mut image_depth = 0usize;
    for (event, range) in Parser::new_ext(markdown, slug::reader_options()).into_offset_iter() {
        let dest_url = match event {
            Event::Start(Tag::Image { .. }) => {
                image_depth += 1;
                continue;
            }
            Event::End(TagEnd::Image) => {
                image_depth = image_depth.saturating_sub(1);
                continue;
            }
            Event::Start(Tag::Link { dest_url, .. }) if image_depth == 0 => dest_url,
            _ => continue,
        };
        let Some(raw) = dest_url.strip_prefix('#') else {
            continue;
        };
        // Browsers percent-decode the fragment before matching it to an id.
        let fragment = percent_decode_str(raw).decode_utf8_lossy();
        if fragment.is_empty() || fragment.eq_ignore_ascii_case("top") {
            continue;
        }
        checked += 1;
        if id_set.contains(fragment.as_ref()) {
            continue;
        }
        dead.push(DeadLink {
            line: line_starts.partition_point(|&s| s <= range.start),
            fragment: raw.to_string(),
            suggestion: closest(&fragment, &ids),
        });
    }
    Report { checked, dead }
}

/// Byte offsets where each line begins; `partition_point(<= offset)` is then
/// the 1-based line number of `offset`. LF, CRLF and a lone CR each end a
/// line, as in Markdown.
fn line_starts(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut starts = vec![0];
    for (i, &b) in bytes.iter().enumerate() {
        let ends_line = b == b'\n' || (b == b'\r' && bytes.get(i + 1) != Some(&b'\n'));
        if ends_line {
            starts.push(i + 1);
        }
    }
    starts
}

/// The heading ID nearest to `fragment` by edit distance (ignoring case),
/// when it's within a typo's reach: at most one edit per four characters,
/// and at least one.
fn closest(fragment: &str, ids: &[String]) -> Option<String> {
    let want = fragment.to_lowercase();
    let limit = (want.chars().count() / 4).max(1);
    let mut best: Option<(usize, &String)> = None;
    // An all-symbol heading has an empty ID; `#` alone is never a fix.
    for id in ids.iter().filter(|id| !id.is_empty()) {
        let d = strsim::levenshtein(&want, id);
        if d <= limit && best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, id));
        }
    }
    best.map(|(_, id)| id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dead(md: &str) -> Vec<DeadLink> {
        check(md).dead
    }

    #[test]
    fn missing_heading_is_reported_with_line_and_suggestion() {
        let md = "# Installation\n\nSee [install](#instalation).\n";
        assert_eq!(
            dead(md),
            [DeadLink {
                line: 3,
                fragment: "instalation".into(),
                suggestion: Some("installation".into()),
            }]
        );
    }

    #[test]
    fn far_off_fragment_gets_no_suggestion() {
        let md = "# Installation\n\n[x](#zebra)\n";
        assert_eq!(dead(md)[0].suggestion, None);
    }

    #[test]
    fn wrong_case_suggests_the_lowercase_id() {
        // Fragment matching is case-sensitive in browsers, so this is dead,
        // but the fix is obvious.
        let md = "# Usage\n\n[x](#Usage)\n";
        let d = dead(md);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].suggestion.as_deref(), Some("usage"));
    }

    #[test]
    fn empty_heading_id_is_never_suggested() {
        let md = "# 🦀\n\n# !!!\n\n[x](#x) [y](#-1)\n";
        let d = dead(md);
        assert_eq!(d.len(), 1, "{:?}", d);
        assert_eq!(d[0].fragment, "x");
        assert_eq!(d[0].suggestion, None);
    }

    #[test]
    fn raw_html_heading_ids_count() {
        // The SPA renders raw HTML headings and keeps their id.
        let md = "<h2 id=\"custom\">Custom</h2>\n\n<h2>Setup</h2>\n\n# Setup\n\n\
                  [a](#custom) [b](#setup) [c](#setup-1)\n";
        let r = check(md);
        assert_eq!(r.checked, 3);
        assert!(r.dead.is_empty(), "{:?}", r.dead);
    }

    #[test]
    fn commented_out_heading_ids_do_not_count() {
        let md = "<!-- <h2 id=\"old\">Old</h2> -->\n\n# Setup\n\n[a](#old) [b](#setup)\n";
        let d = dead(md);
        assert_eq!(d.len(), 1, "{:?}", d);
        assert_eq!(d[0].fragment, "old");
    }

    #[test]
    fn existing_headings_pass() {
        let md = "# Hello, World!\n\n## What's up?\n\n[a](#hello-world) [b](#whats-up)\n";
        let r = check(md);
        assert_eq!(r.checked, 2);
        assert!(r.dead.is_empty());
    }

    #[test]
    fn duplicate_headings_resolve_with_suffixes() {
        let md = "# Setup\n\n## Setup\n\n## Setup\n\n[a](#setup) [b](#setup-1) [c](#setup-2) [d](#setup-3)\n";
        let d = dead(md);
        assert_eq!(d.len(), 1, "{:?}", d);
        assert_eq!(d[0].fragment, "setup-3");
    }

    #[test]
    fn links_in_code_are_ignored() {
        let md = "# Real\n\n`[x](#nope)`\n\n```\n[y](#nope)\n```\n\n    [z](#nope)\n";
        let r = check(md);
        assert_eq!(r.checked, 0);
        assert!(r.dead.is_empty());
    }

    #[test]
    fn links_with_a_path_or_url_are_out_of_scope() {
        let md = "# Real\n\n[a](other.md#nope) [b](https://example.com/#nope) [c](./#nope)\n";
        assert_eq!(check(md).checked, 0);
    }

    #[test]
    fn bare_hash_and_top_are_skipped() {
        let md = "# Real\n\n[a](#) [b](#top)\n";
        assert_eq!(check(md).checked, 0);
    }

    #[test]
    fn reference_style_links_are_checked() {
        let md = "# Real\n\nSee [the part][p].\n\n[p]: #missing\n";
        let d = dead(md);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].line, 3);
    }

    #[test]
    fn percent_encoded_fragment_is_decoded() {
        let md = "# Über uns\n\n[x](#%C3%BCber-uns)\n";
        assert!(dead(md).is_empty());
    }

    #[test]
    fn links_inside_image_descriptions_are_alt_text() {
        let md = "# Real\n\n![[label](#missing)](image.png)\n";
        assert_eq!(check(md).checked, 0);
        // A link wrapping an image is still a link.
        let md = "# Real\n\n[![logo](l.png)](#missing) [![x](x.png)](#real)\n";
        let r = check(md);
        assert_eq!(r.checked, 2);
        assert_eq!(r.dead.len(), 1);
        assert_eq!(r.dead[0].fragment, "missing");
    }

    #[test]
    fn images_are_not_links() {
        let md = "# Real\n\n![alt](#nope)\n";
        assert_eq!(check(md).checked, 0);
    }

    #[test]
    fn cr_and_crlf_line_endings_count() {
        let lines = |md: &str| dead(md).iter().map(|d| d.line).collect::<Vec<_>>();
        assert_eq!(lines("# Real\r\r[x](#missing)\r"), [3]);
        assert_eq!(lines("# Real\r\n\r\n[x](#missing)\r\n"), [3]);
        assert_eq!(lines("# Real\n\r\n\r[x](#missing)\n"), [4]);
    }

    #[test]
    fn line_numbers_count_from_one() {
        let md = "[x](#a)\n\n\n[y](#b)\n";
        let lines: Vec<usize> = dead(md).iter().map(|d| d.line).collect();
        assert_eq!(lines, [1, 4]);
    }
}
