//! Finds a query's matches in a section's text and cuts a snippet around them.
//!
//! Tantivy's own `SnippetGenerator` can't be used: a fuzzy query doesn't tell
//! it which terms it matched, so a typo would get an empty snippet.

use std::collections::BTreeSet;
use std::ops::Range;

use tantivy::tokenizer::{TextAnalyzer, Token};

use super::chunker::{collapse_whitespace, nfc};

/// Length of a snippet, in characters.
const SNIPPET_CHARS: usize = 160;

/// Shorter words are never matched fuzzily: too many of them are one or two
/// edits apart.
pub const MIN_FUZZY_CHARS: usize = 4;

/// The words and quoted phrases of a query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedQuery {
    pub terms: Vec<QueryTerm>,
    pub phrases: Vec<Vec<String>>,
    /// The edit distance (0 to 2) within which a [`TermKind::Typo`] matches.
    pub typo_distance: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryTerm {
    pub text: String,
    pub kind: TermKind,
}

/// How a word is matched. A parsed query has only `Exact` ones: the others
/// depend on which documents are searched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TermKind {
    Exact,
    /// Matched exactly, but so common that it says little next to a typo.
    Common,
    /// Matched by words that are spelled almost like it.
    Typo,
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
                    if !parsed.terms.iter().any(|t| t.text == word.text) {
                        parsed.terms.push(QueryTerm {
                            text: word.text,
                            kind: TermKind::Exact,
                        });
                    }
                }
            }
        }
        parsed
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty() && self.phrases.is_empty()
    }

    /// A query for each term, then one for each phrase.
    pub fn units(&self) -> Vec<Self> {
        let unit = |terms, phrases| Self {
            terms,
            phrases,
            typo_distance: self.typo_distance,
        };
        let terms = self.terms.iter().map(|t| unit(vec![t.clone()], vec![]));
        let phrases = self.phrases.iter().map(|p| unit(vec![], vec![p.clone()]));
        terms.chain(phrases).collect()
    }

    pub fn has_typos(&self) -> bool {
        self.terms.iter().any(|term| term.kind == TermKind::Typo)
    }

    /// Mark the words as common that are in more than half of `total` texts, and
    /// in more than any typo is. There is no list of stop words, so this goes by
    /// what is searched. `counts` has the number of texts each unit is in.
    pub fn mark_common(&mut self, counts: &[usize], total: usize) {
        let of_typos = self.terms.iter().zip(counts);
        let of_typos = of_typos.filter(|(term, _)| term.kind == TermKind::Typo);
        let most = of_typos.map(|(_, &count)| count).max().unwrap_or(0);
        for (term, &count) in self.terms.iter_mut().zip(counts) {
            if term.kind == TermKind::Exact && count * 2 > total && count > most {
                term.kind = TermKind::Common;
            }
        }
    }

    /// The kind of each of the [`units`](Self::units).
    pub fn unit_kinds(&self) -> impl Iterator<Item = TermKind> + '_ {
        let phrases = self.phrases.iter().map(|_| TermKind::Exact);
        self.terms.iter().map(|t| t.kind).chain(phrases)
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
    kind: TermKind,
    /// Which term or phrase of the query this matches.
    unit: usize,
}

/// The part of `body` that matches the query best, or `None` when nothing in
/// it matches.
pub fn extract(body: &str, query: &ParsedQuery, analyzer: &mut TextAnalyzer) -> Option<Snippet> {
    let spans = find_spans(&tokenize(body, analyzer), query);
    // Byte offset of each character, and of the end.
    let chars: Vec<usize> = body
        .char_indices()
        .map(|(i, _)| i)
        .chain([body.len()])
        .collect();
    let char_of = |byte: usize| chars.partition_point(|&b| b < byte);

    let group = best_group(&spans, char_of)?;
    let of_kind = |kind| group.iter().find(|s| s.kind == kind);
    let first = of_kind(TermKind::Exact)
        .or_else(|| of_kind(TermKind::Typo))
        .unwrap_or(&group[0]);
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

/// The numbers of the query's units that match in at least one of `texts`.
pub fn matched_units(
    texts: &[String],
    query: &ParsedQuery,
    analyzer: &mut TextAnalyzer,
) -> BTreeSet<usize> {
    let mut units = BTreeSet::new();
    for text in texts {
        let spans = find_spans(&tokenize(text, analyzer), query);
        units.extend(spans.iter().map(|span| span.unit));
    }
    units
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

/// Every match, in text order.
fn find_spans(tokens: &[Token], query: &ParsedQuery) -> Vec<Span> {
    let mut spans = Vec::new();
    let distance = usize::from(query.typo_distance);
    for (unit, term) in query.terms.iter().enumerate() {
        let matches = |token: &&Token| match term.kind {
            TermKind::Exact | TermKind::Common => token.text == term.text,
            TermKind::Typo => strsim::osa_distance(&token.text, &term.text) <= distance,
        };
        spans.extend(tokens.iter().filter(matches).map(|token| Span {
            bytes: token.offset_from..token.offset_to,
            kind: term.kind,
            unit,
        }));
    }
    for (i, phrase) in query.phrases.iter().enumerate() {
        for words in tokens.windows(phrase.len()) {
            if words.iter().map(|t| &t.text).eq(phrase) {
                spans.push(Span {
                    bytes: words[0].offset_from..words[words.len() - 1].offset_to,
                    kind: TermKind::Exact,
                    unit: query.terms.len() + i,
                });
            }
        }
    }
    spans.sort_by_key(|s| (s.bytes.start, s.bytes.end));
    spans
}

/// The run of spans within one snippet's length that covers most of the
/// query, common words last. The earliest such run wins a tie.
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
        let mut units: Vec<_> = group.iter().map(|s| (s.unit, s.kind)).collect();
        units.sort_unstable_by_key(|(unit, _)| *unit);
        units.dedup();
        let score = (coverage(units.into_iter().map(|(_, kind)| kind)), len);
        if best.is_none() || score > best_score {
            best = Some(group);
            best_score = score;
        }
    }
    best
}

/// How well the matched `units` of a query cover it, for comparison: first by
/// how many aren't common words, then by how many of those are spelled as in
/// the query, then by how many there are at all.
pub fn coverage(units: impl Iterator<Item = TermKind>) -> (usize, usize, usize) {
    units.fold((0, 0, 0), |(telling, exact, all), kind| match kind {
        TermKind::Exact => (telling + 1, exact + 1, all + 1),
        TermKind::Typo => (telling + 1, exact, all + 1),
        TermKind::Common => (telling, exact, all + 1),
    })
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
    /// Words that aren't in `body` are typos.
    fn snippet(body: &str, query: &str, fuzzy: u8) -> Option<(String, usize)> {
        let mut query = parse(query);
        query.typo_distance = fuzzy;
        let words = tokenize(body, &mut analyzer());
        for term in &mut query.terms {
            let known = words.iter().any(|t| t.text == term.text);
            if fuzzy > 0 && !known && can_be_fuzzy(&term.text) {
                term.kind = TermKind::Typo;
            }
        }
        let found = extract(body, &query, &mut analyzer())?;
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
        let terms = |query: &str| -> Vec<String> {
            let terms = parse(query).terms.into_iter();
            terms.map(|t| t.text).collect()
        };
        let query = "The \"Token Refresh\" the API-key \"solo\" \"!!\"";
        assert_eq!(terms(query), ["the", "api", "key"]);
        let query = parse(query);
        assert_eq!(query.units().len(), 5);
        assert_eq!(query.unit_kinds().count(), 5);
        assert_eq!(query.phrases, [vec!["token", "refresh"], vec!["solo"]]);
        assert_eq!(terms("a \"b c"), ["a", "b", "c"]);
        assert!(parse(" \"\" ?! ").is_empty());
        assert_eq!(terms("re\u{301}sume\u{301}"), ["résumé"]);
        assert!(can_be_fuzzy("éééé") && !can_be_fuzzy("ééé"));
    }

    #[test]
    fn a_common_word_does_not_draw_the_snippet_from_a_typo() {
        let mut query = parse("the daemn");
        query.typo_distance = 1;
        query.terms[0].kind = TermKind::Common;
        query.terms[1].kind = TermKind::Typo;
        let body = format!("the the the\n{}\na\ndaemon", "word ".repeat(60));
        let found = extract(&body, &query, &mut analyzer()).unwrap();
        assert_eq!(found.lines_before, 3);
        assert_eq!(found.highlights.len(), 1);
        assert_eq!(&found.text[found.highlights[0].clone()], "daemon");
        // The line is the typo's even when both are in the snippet.
        let found = extract("the\ndaemon", &query, &mut analyzer()).unwrap();
        assert_eq!((found.lines_before, found.highlights.len()), (1, 2));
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
