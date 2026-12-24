//! Reads the tags of raw HTML in Markdown, as a browser would.

use crate::slug::decode_entities;

/// Elements whose content a browser reads as text, not as tags.
const TEXT_ONLY: [&str; 8] = [
    "script", "style", "textarea", "title", "xmp", "iframe", "noembed", "noframes",
];

/// A start tag, such as `<img src="a.png">`.
#[derive(Debug, PartialEq, Eq)]
pub struct StartTag<'a> {
    /// The element's name, as written.
    pub name: &'a str,
    /// Byte offset of the `<`.
    pub start: usize,
    /// Names and undecoded values. An attribute without a value has an empty one.
    attributes: Vec<(&'a str, &'a str)>,
}

impl StartTag<'_> {
    /// Whether the element is a `name`, in any case.
    pub fn is(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }

    /// The value of the attribute `name`, with character references decoded.
    pub fn attribute(&self, name: &str) -> Option<String> {
        // Browsers use the first of two attributes with one name.
        self.attributes
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, value)| decode_entities(value))
    }
}

/// The start tags in `html`. There are none in comments, in elements that hold
/// only text (such as `<script>`), or after a tag or comment that isn't closed.
pub fn start_tags(html: &str) -> Vec<StartTag<'_>> {
    let mut tags = Vec::new();
    let mut at = 0;
    while let Some(found) = html[at..].find('<') {
        let start = at + found;
        let rest = &html[start + 1..];
        let after = if let Some(comment) = rest.strip_prefix("!--") {
            comment_end(comment)
        } else if rest.starts_with(|c: char| c.is_ascii_alphabetic()) {
            read_tag(rest).map(|(name, attributes, after)| {
                tags.push(StartTag {
                    name,
                    start,
                    attributes,
                });
                match TEXT_ONLY.iter().find(|n| name.eq_ignore_ascii_case(n)) {
                    Some(name) => skip_text(after, name),
                    None => after,
                }
            })
        } else if let Some(end_tag) = rest
            .strip_prefix('/')
            .filter(|r| r.starts_with(|c: char| c.is_ascii_alphabetic()))
        {
            read_tag(end_tag).map(|(_, _, after)| after)
        } else if rest.starts_with(['!', '?', '/']) {
            rest.split_once('>').map(|(_, after)| after)
        } else {
            Some(rest)
        };
        let Some(after) = after else { break };
        at = html.len() - after.len();
    }
    tags
}

/// What follows the comment that `rest` is in, just after its `<!--`.
fn comment_end(rest: &str) -> Option<&str> {
    // `<!-->` and `<!--->` are whole comments.
    if let Some(after) = rest.strip_prefix('>').or(rest.strip_prefix("->")) {
        return Some(after);
    }
    let mut closing = rest.match_indices('>').map(|(at, _)| rest.split_at(at));
    closing
        .find(|(comment, _)| comment.ends_with("--") || comment.ends_with("--!"))
        .map(|(_, after)| &after[1..])
}

/// `html` from the end tag of the element `name` on, or nothing if there is none.
fn skip_text<'a>(html: &'a str, name: &str) -> &'a str {
    for (start, _) in html.match_indices("</") {
        let rest = &html.as_bytes()[start + 2..];
        let (found, after) = rest.split_at(name.len().min(rest.len()));
        let ends_name = |b: &u8| b.is_ascii_whitespace() || matches!(b, b'/' | b'>');
        if found.eq_ignore_ascii_case(name.as_bytes()) && after.first().is_some_and(ends_name) {
            return &html[start..];
        }
    }
    ""
}

/// The name and attributes of the tag that `rest` starts with, just after its
/// `<` or `</`, and what follows the tag. `None` if the tag isn't closed.
#[allow(clippy::type_complexity)]
fn read_tag(rest: &str) -> Option<(&str, Vec<(&str, &str)>, &str)> {
    let ends_name = |c: char| c.is_ascii_whitespace() || c == '/' || c == '>';
    let mut attributes = Vec::new();
    let (name, mut rest) = rest.split_at(rest.find(ends_name)?);
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        if let Some(after) = rest.strip_prefix('>') {
            return Some((name, attributes, after));
        }
        // A `=` that comes first is part of the name.
        let first = rest.chars().next()?.len_utf8();
        let end = first + rest[first..].find(|c| ends_name(c) || c == '=')?;
        let (attribute, after) = rest.split_at(end);
        let Some(value) = after.trim_ascii_start().strip_prefix('=') else {
            attributes.push((attribute, ""));
            rest = after;
            continue;
        };
        let value = value.trim_ascii_start();
        let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''));
        let (value, after) = match quote {
            Some(quote) => value[1..].split_once(quote)?,
            None => value.split_at(value.find(|c: char| c.is_ascii_whitespace() || c == '>')?),
        };
        attributes.push((attribute, value));
        rest = after;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources(html: &str) -> Vec<String> {
        let tags = start_tags(html);
        tags.iter().filter_map(|tag| tag.attribute("src")).collect()
    }

    #[test]
    fn attributes_as_browsers_read_them() {
        for html in [
            "<img src=\"a.png\">",
            "<img src='a.png'/>",
            "<img src=a.png>",
            "<IMG\n alt = 'x > y' hidden SRC = a.png >",
            "<img/src=a.png>",
            "<img src='a.png' src='b.png'>",
            "<img =x src=a.png>",
            "a < b <br/> <img src='a.png'>",
            "</p title='>'><img src=a.png>",
        ] {
            assert_eq!(sources(html), ["a.png"], "{html}");
        }
        assert_eq!(sources("<img src src='b.png'>"), [""]);
        assert_eq!(
            sources("<img src='a&amp;b&#233;&copy.png'>"),
            ["a&bé&copy.png"]
        );
        assert_eq!(sources("<img src=\"é's.png\">"), ["é's.png"]);
        for html in [
            "<img data-src='a.png'>",
            "<img alt=\"src='a.png'\">",
            "<img src='a.png'",
        ] {
            assert_eq!(sources(html), [""; 0], "{html}");
        }
    }

    #[test]
    fn tags_that_are_not_read() {
        for hidden in [
            "<!-- <img src=x> -->",
            "<!-- <img src=x> --!>",
            "<!-->",
            "<!--->",
            "<!DOCTYPE html>",
            "<?php echo ?>",
            "</ img src=x>",
            "<![CDATA[ <img src=x>",
            "<script>'<img src=x>'</script>",
            "<STYLE>/* <img src=x> </styles> */</Style >",
            "<textarea><img src=x></textarea/>",
        ] {
            let html = format!("{hidden}<img src=a.png>");
            assert_eq!(sources(&html), ["a.png"], "{html}");
        }
        for html in [
            "<!-- <img src=x>",
            "<script><img src=x>",
            "<script><img src=x></script",
        ] {
            assert_eq!(sources(html), [""; 0], "{html}");
        }
    }

    #[test]
    fn start_is_the_offset_of_the_tag() {
        let html = "é <p> <img src=a.png>";
        let starts: Vec<_> = start_tags(html).iter().map(|tag| tag.start).collect();
        assert_eq!(
            starts,
            [html.find("<p").unwrap(), html.find("<img").unwrap()]
        );
    }
}
