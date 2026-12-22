//! Finds a query's matches in a section's text and cuts a snippet around them.
//!
//! Tantivy's own `SnippetGenerator` can't be used: a fuzzy query doesn't tell
//! it which terms it matched, so a typo would get an empty snippet.

use std::ops::Range;

use tantivy::tokenizer::{TextAnalyzer, Token};

use super::chunker::{collapse_whitespace, nfc};

/// Length of a snippet, in characters.
const SNIPPET_CHARS: usize = 160;

/// Shorter words are never matched fuzzily: too many of them are one or two
/// edits apart.
pub const MIN_FUZZY_CHARS: usize = 4;

/// The words and quoted phrases of a query.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedQuery {
    pub terms: Vec<String>,
    pub phrases: Vec<Vec<String>>,
}

impl ParsedQuery {
    /// Text in double quotes is a phrase. A quote that is never closed is
    /// ignored.
    pub fn parse(query: &str, analyzer: &mut TextAnalyzer) -> Self {
        let query = nfc(query);
        let parts: Vec<&str> = query.split('"').collect();
        let mut parsed = Self::default();
        for (i, part) in parts.iter().enumerate() {
            let words = tokenize(part, analyzer);
            if i % 2 == 1 && i + 1 < parts.len() {
                let phrase: Vec<_> = words.into_iter().map(|t| t.text).collect();
                if !phrase.is_empty() && !parsed.phrases.contains(&phrase) {
                    parsed.phrases.push(phrase);
                }
            } else {
                for word in words {
                    if !parsed.terms.contains(&word.text) {
                        parsed.terms.push(word.text);
                    }
                }
            }
        }
        parsed
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty() && self.phrases.is_empty()
    }

    pub fn has_fuzzy_terms(&self) -> bool {
        self.terms.iter().any(|term| can_be_fuzzy(term))
    }
}

pub fn can_be_fuzzy(term: &str) -> bool {
    term.chars().count() >= MIN_FUZZY_CHARS
}

pub fn tokenize(text: &str, analyzer: &mut TextAnalyzer) -> Vec<Token> {
    let mut tokens = Vec::new();
    analyzer
        .token_stream(text)
        .process(&mut |token| tokens.push(token.clone()));
    tokens
}

#[derive(Debug, PartialEq, Eq)]
pub struct Snippet {
    /// One line of text.
    pub text: String,
    /// Byte ranges of the matches in `text`.
    pub highlights: Vec<Range<usize>>,
    /// How many line breaks come before the match in the body.
    pub lines_before: usize,
}

/// One match in the body.
#[derive(Debug, Clone)]
struct Span {
    bytes: Range<usize>,
    exact: bool,
    /// Which term or phrase of the query this matches.
    unit: usize,
}

/// The part of `body` that matches the query best, or `None` when nothing in
/// it matches. `fuzzy` is the edit distance allowed for unquoted words.
pub fn extract(
    body: &str,
    query: &ParsedQuery,
    fuzzy: u8,
    analyzer: &mut TextAnalyzer,
) -> Option<Snippet> {
    let spans = find_spans(&tokenize(body, analyzer), query, fuzzy);
    // Byte offset of each character, and of the end.
    let chars: Vec<usize> = body
        .char_indices()
        .map(|(i, _)| i)
        .chain([body.len()])
        .collect();
    let char_of = |byte: usize| chars.partition_point(|&b| b < byte);

    let group = best_group(&spans, char_of)?;
    let first = group.iter().find(|s| s.exact).unwrap_or(&group[0]);
    let lines_before = count_newlines(&body[..first.bytes.start]);
    let matched = group[0].bytes.start..group.iter().map(|s| s.bytes.end).max()?;

    // Share what is left of the length between both sides.
    let (from, to) = (char_of(matched.start), char_of(matched.end));
    let spare = SNIPPET_CHARS.saturating_sub(to - from);
    let after = (spare - (spare / 2).min(from)).min(chars.len() - 1 - to);
    let before = (spare - after).min(from);
    let start = word_start(body, chars[from - before], matched.start);
    let end = word_end(body, chars[to + after], matched.end);
    let (text, highlights) = render(body, start..end, &merge(&spans, start..end));
    Some(Snippet {
        text,
        highlights,
        lines_before,
    })
}

/// The first characters of `body` on one line.
pub fn preview(body: &str) -> String {
    let text = collapse_whitespace(body);
    match text.char_indices().nth(SNIPPET_CHARS) {
        None => text,
        Some((cut, _)) => format!("{}...", text[..word_end(&text, cut, 0)].trim_end()),
    }
}

fn count_newlines(text: &str) -> usize {
    text.bytes().filter(|&b| b == b'\n').count()
}

/// Every match, in text order. A word counts as a fuzzy match only for terms
/// that have no exact match here, so searching for "form" doesn't highlight
/// each "from" next to it.
fn find_spans(tokens: &[Token], query: &ParsedQuery, fuzzy: u8) -> Vec<Span> {
    let mut spans = Vec::new();
    for (unit, term) in query.terms.iter().enumerate() {
        let span = |token: &Token, exact| Span {
            bytes: token.offset_from..token.offset_to,
            exact,
            unit,
        };
        let known = spans.len();
        let exact = tokens.iter().filter(|t| t.text == *term);
        spans.extend(exact.map(|t| span(t, true)));
        if spans.len() == known && fuzzy > 0 && can_be_fuzzy(term) {
            let close = tokens
                .iter()
                .filter(|t| strsim::osa_distance(&t.text, term) <= usize::from(fuzzy));
            spans.extend(close.map(|t| span(t, false)));
        }
    }
    for (i, phrase) in query.phrases.iter().enumerate() {
        for words in tokens.windows(phrase.len()) {
            if words.iter().map(|t| &t.text).eq(phrase) {
                spans.push(Span {
                    bytes: words[0].offset_from..words[words.len() - 1].offset_to,
                    exact: true,
                    unit: query.terms.len() + i,
                });
            }
        }
    }
    spans.sort_by_key(|s| (s.bytes.start, s.bytes.end));
    spans
}

/// The run of spans within one snippet's length that covers most of the
/// query, exact matches first. The earliest such run wins a tie.
fn best_group(spans: &[Span], char_of: impl Fn(usize) -> usize) -> Option<&[Span]> {
    let mut best = None;
    let mut best_score = Default::default();
    for (i, first) in spans.iter().enumerate() {
        let limit = char_of(first.bytes.start) + SNIPPET_CHARS;
        let len = spans[i..]
            .iter()
            .take_while(|s| char_of(s.bytes.end) <= limit)
            .count()
            // A phrase can be longer than a snippet.
            .max(1);
        let group = &spans[i..i + len];
        let count = |exact: bool| {
            let mut units: Vec<usize> = group
                .iter()
                .filter(|s| s.exact == exact)
                .map(|s| s.unit)
                .collect();
            let total = units.len();
            units.sort_unstable();
            units.dedup();
            (units.len(), total)
        };
        let score = (count(true), count(false));
        if best.is_none() || score > best_score {
            best = Some(group);
            best_score = score;
        }
    }
    best
}

/// Move `at` forward out of a word that it cuts, but not past `max`.
fn word_start(text: &str, at: usize, max: usize) -> usize {
    if at == 0 || text[..at].ends_with(char::is_whitespace) {
        return at;
    }
    text[at..max]
        .find(char::is_whitespace)
        .map_or(at, |i| at + i)
}

/// Move `at` back out of a word that it cuts, but not before `min`.
fn word_end(text: &str, at: usize, min: usize) -> usize {
    if at == text.len() || text[at..].starts_with(char::is_whitespace) {
        return at;
    }
    text[min..at]
        .rfind(char::is_whitespace)
        .map_or(at, |i| min + i)
}

/// The byte ranges of the spans inside `window`, with overlapping ones joined.
fn merge(spans: &[Span], window: Range<usize>) -> Vec<Range<usize>> {
    let mut merged: Vec<Range<usize>> = Vec::new();
    let inside = |s: &&Span| s.bytes.start >= window.start && s.bytes.end <= window.end;
    for span in spans.iter().filter(inside) {
        match merged.last_mut() {
            Some(last) if span.bytes.start <= last.end => {
                last.end = last.end.max(span.bytes.end);
            }
            _ => merged.push(span.bytes.clone()),
        }
    }
    merged
}

/// Put `window` of `body` on one line, with `...` where text was cut off,
/// and find where the highlights ended up.
fn render(
    body: &str,
    window: Range<usize>,
    highlights: &[Range<usize>],
) -> (String, Vec<Range<usize>>) {
    let mut text = String::new();
    if !body[..window.start].trim().is_empty() {
        text.push_str("...");
    }
    let mut placed = Vec::new();
    let mut highlights = highlights.iter().peekable();
    let mut started = 0;
    let (mut space, mut any) = (false, false);
    for (i, c) in body[window.clone()].char_indices() {
        if c.is_whitespace() {
            space = any;
            continue;
        }
        if std::mem::take(&mut space) {
            text.push(' ');
        }
        any = true;
        let at = window.start + i;
        // Highlights start and end with a letter or digit, never a space.
        if highlights.peek().is_some_and(|h| h.start == at) {
            started = text.len();
        }
        text.push(c);
        if highlights.next_if(|h| h.end == at + c.len_utf8()).is_some() {
            placed.push(started..text.len());
        }
    }
    if !body[window.end..].trim().is_empty() {
        text.push_str("...");
    }
    (text, placed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::lexical::analyzer;

    fn parse(query: &str) -> ParsedQuery {
        ParsedQuery::parse(query, &mut analyzer())
    }

    /// The snippet with its highlights in brackets, and the lines before it.
    fn snippet(body: &str, query: &str, fuzzy: u8) -> Option<(String, usize)> {
        let found = extract(body, &parse(query), fuzzy, &mut analyzer())?;
        let mut text = found.text;
        for h in found.highlights.iter().rev() {
            text.insert(h.end, ']');
            text.insert(h.start, '[');
        }
        Some((text, found.lines_before))
    }

    fn found(text: &str, lines_before: usize) -> Option<(String, usize)> {
        Some((text.to_string(), lines_before))
    }

    #[test]
    fn queries_split_into_terms_and_phrases() {
        let query = parse("The \"Token Refresh\" the API-key \"solo\" \"!!\"");
        assert_eq!(query.terms, ["the", "api", "key"]);
        assert_eq!(query.phrases, [vec!["token", "refresh"], vec!["solo"]]);
        assert_eq!(parse("a \"b c").terms, ["a", "b", "c"]);
        assert!(parse(" \"\" ?! ").is_empty());
        assert_eq!(parse("re\u{301}sume\u{301}").terms, ["résumé"]);
        assert!(!parse("api \"daemon\"").has_fuzzy_terms());
        assert!(parse("éééé").has_fuzzy_terms());
    }

    #[test]
    fn exact_and_fuzzy_words_are_highlighted() {
        let body = "\n\nstarts the\nshared Daemon now";
        let expected = found("starts the shared [Daemon] now", 3);
        assert_eq!(snippet(body, "daemon", 0), expected);
        assert_eq!(snippet(body, "daemn", 1), expected);
        assert_eq!(snippet(body, "deamon", 1), expected, "transposition");
        assert_eq!(snippet(body, "daemn", 0), None);
        assert_eq!(snippet(body, "\"daemn\"", 1), None);
        assert_eq!(snippet(body, "teh", 1), None, "too short");
    }

    #[test]
    fn fuzzy_matches_yield_to_exact_ones() {
        let body = "from here\nthe form is from";
        assert_eq!(
            snippet(body, "form", 1),
            found("from here the [form] is from", 1)
        );
    }

    #[test]
    fn phrases_match_whole_and_across_lines() {
        let body = "token then\nthe token\nrefresh, token refresh";
        assert_eq!(
            snippet(body, "\"token refresh\"", 1),
            found("token then the [token refresh], [token refresh]", 1)
        );
        assert_eq!(snippet(body, "\"refresh the\"", 1), None);
        // A word that is also in the phrase doesn't split the highlight.
        assert_eq!(
            snippet("a token refresh b", "refresh \"token refresh\"", 0),
            found("a [token refresh] b", 0)
        );
    }

    #[test]
    fn long_text_is_cut_at_words_around_the_densest_match() {
        let filler = "filler words go here ".repeat(20);
        let body = format!("alpha {filler}\n{filler} alpha beta\n{filler}");
        let (text, lines_before) = snippet(&body, "alpha beta", 0).unwrap();
        assert_eq!(lines_before, 1);
        assert!(text.contains("[alpha] [beta]"), "{text}");
        assert!(text.starts_with("...") && text.ends_with("..."), "{text}");
        assert!(text.chars().count() <= SNIPPET_CHARS + 10, "{text}");
        for word in text.trim_matches('.').split_whitespace() {
            assert!("filler words go here [alpha] [beta]".contains(word));
        }
    }

    #[test]
    fn windows_respect_character_boundaries() {
        let wide = "語".repeat(400);
        let body = format!("{wide} daemon {wide}");
        let (text, _) = snippet(&body, "daemon", 0).unwrap();
        assert!(text.contains("[daemon]"));
        assert!(text.chars().count() <= SNIPPET_CHARS + 10);
        assert_eq!(preview(&wide).chars().count(), SNIPPET_CHARS + 3);
    }

    #[test]
    fn phrases_longer_than_a_snippet() {
        let words = "abcdefghij ".repeat(30);
        let (text, _) = snippet(&words, &format!("\"{words}\""), 0).unwrap();
        assert_eq!(text, format!("[{}]", words.trim_end()));
    }

    #[test]
    fn overlapping_phrases_past_the_window_keep_their_highlight() {
        let (text, _) = snippet(&"ha ".repeat(100), "\"ha ha\"", 0).unwrap();
        assert!(
            text.starts_with("[ha ha") && text.ends_with("ha]..."),
            "{text}"
        );
    }

    #[test]
    fn previews_are_one_line() {
        assert_eq!(preview("\n\none\n  two\n"), "one two");
        assert_eq!(preview(""), "");
        let long = preview(&"word ".repeat(100));
        assert!(long.ends_with("word..."), "{long}");
        assert!(long.chars().count() <= SNIPPET_CHARS + 3);
    }
}
