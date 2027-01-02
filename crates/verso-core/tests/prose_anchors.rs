//! How well comments keep their place in paragraphs when edits near them add up over several
//! commits. `table_anchors.rs` has the same for tables, and the outcome of each kind of edit.
//!
//! To see the counts, run:
//!
//! ```text
//! cargo test -p verso-core --test prose_anchors counts -- --nocapture
//! ```

mod anchoring;

use std::ops::Range;

use anchoring::{removed_in, Course, Rng, COMMITS, FOLLOWED};

/// Few enough that the anchored text often occurs elsewhere too.
const WORDS: &[&str] = &[
    "the", "server", "sends", "a", "request", "to", "each", "client", "before", "it", "writes",
    "data", "and", "waits", "for", "an", "answer", "when", "queue", "is", "empty", "job", "stops",
    "every", "user", "can", "read", "their", "own", "files", "but", "not", "change", "limit", "of",
    "ten", "tasks", "per", "day", "stays", "in", "place", "until", "next", "release", "we", "keep",
    "old", "logs", "with", "this", "setting",
];

/// A word, and whether it is part of the anchored text.
type Word = (&'static str, bool);

/// The text of `paragraphs`, and where the anchored words are, if they are there.
fn render(paragraphs: &[Vec<Word>]) -> (String, Option<Range<usize>>) {
    let mut text = String::new();
    let mut anchored: Option<Range<usize>> = None;
    for paragraph in paragraphs {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        for (i, &(word, is_anchored)) in paragraph.iter().enumerate() {
            if i > 0 {
                text.push(' ');
            }
            let start = text.len();
            text.push_str(word);
            if is_anchored {
                let from = anchored.map_or(start, |at| at.start);
                anchored = Some(from..text.len());
            }
        }
        text.push('.');
    }
    text.push('\n');
    (text, anchored)
}

/// Replace, add or remove one of the words of `paragraph` at the indexes `at`, but not an
/// anchored one.
fn edit(paragraph: &mut Vec<Word>, at: Range<usize>, anchored: &[&str], rng: &mut Rng) {
    let others: Vec<usize> = at.filter(|&i| !paragraph[i].1).collect();
    // The anchored words aren't written again, or it would be hard to say what is wrong.
    let words: Vec<&str> = (WORDS.iter().copied())
        .filter(|word| !anchored.contains(word))
        .collect();
    let word = (rng.of(&words).unwrap(), false);
    let Some(i) = rng.of(&others) else {
        return paragraph.push(word);
    };
    match rng.pick(0..4) {
        0 => paragraph.insert(i, word),
        1 if others.len() > 3 => _ = paragraph.remove(i),
        _ => paragraph[i] = word,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Edited {
    /// Any words of the text.
    Any,
    /// At most 6 words from the anchored text.
    Near,
    /// The same, and one commit removes the anchored text.
    NearAndTextRemoved,
    /// The same, and one commit removes the paragraph that it is in.
    NearAndParagraphRemoved,
}

const SHORT: Range<usize> = 8..16;
const LONG: Range<usize> = 40..80;

const EDITS: [(&str, Edited); 4] = [
    ("any words edited", Edited::Any),
    ("words nearby edited", Edited::Near),
    (
        "words nearby edited, anchored text removed",
        Edited::NearAndTextRemoved,
    ),
    (
        "words nearby edited, its paragraph removed",
        Edited::NearAndParagraphRemoved,
    ),
];

/// Follow comments on one to three words, in paragraphs with so many `words`. If `is_moved`,
/// half of the commits add a paragraph at the top as well.
fn follow_comments(name: &str, words: &Range<usize>, edited: Edited, is_moved: bool) -> Course {
    let mut rng = Rng::new(name);
    let mut course = Course::default();
    while course.comments() < FOLLOWED {
        let new_paragraph = |rng: &mut Rng| -> Vec<Word> {
            let words = 0..rng.pick(words.clone());
            words.map(|_| (rng.of(WORDS).unwrap(), false)).collect()
        };
        let mut paragraphs: Vec<Vec<Word>> = (0..rng.pick(3..7))
            .map(|_| new_paragraph(&mut rng))
            .collect();
        let mut own = rng.pick(0..paragraphs.len());
        let len = rng.pick(1..4);
        let mut at = rng.pick(0..paragraphs[own].len() - len);
        let anchored = &mut paragraphs[own][at..at + len];
        anchored.iter_mut().for_each(|word| word.1 = true);
        let anchored: Vec<&str> = anchored.iter().map(|word| word.0).collect();

        let removed_in = removed_in(&mut rng);
        let (text, span) = render(&paragraphs);
        let (mut texts, mut spans) = (vec![text], vec![span]);
        for i in 0..COMMITS {
            match edited {
                Edited::NearAndTextRemoved if i == removed_in => {
                    paragraphs[own].retain(|word| !word.1);
                }
                Edited::NearAndParagraphRemoved if i == removed_in => _ = paragraphs.remove(own),
                Edited::Any => {
                    let paragraph = rng.pick(0..paragraphs.len());
                    let paragraph = &mut paragraphs[paragraph];
                    edit(paragraph, 0..paragraph.len(), &anchored, &mut rng);
                }
                _ => {
                    // If its paragraph is gone, what took its place is edited.
                    let last = paragraphs.len() - 1;
                    let paragraph = &mut paragraphs[own.min(last)];
                    let now = paragraph.iter().position(|word| word.1);
                    at = now.unwrap_or(at).min(paragraph.len());
                    let near = at.saturating_sub(6)..(at + len + 6).min(paragraph.len());
                    edit(paragraph, near, &anchored, &mut rng);
                }
            }
            if is_moved && rng.pick(0..2) == 0 {
                paragraphs.insert(0, new_paragraph(&mut rng));
                own += 1;
            }
            let (text, span) = render(&paragraphs);
            texts.push(text);
            spans.push(span);
        }
        course.follow(&texts, &spans);
    }
    course
}

#[derive(Clone, Copy, PartialEq)]
enum OwnLine {
    Kept,
    /// The old text is still a part of it. Otherwise, a commit is enough to attach the
    /// comment to another copy, or to lose it.
    Extended,
    Removed,
}

/// Follow comments on a whole line, in a text that has the same line at least twice. A new
/// comment then has no context, and only its offsets tell which line it is on. Once it has
/// moved, the lines around it are stored too. Each commit changes another line, or adds one
/// above, which moves the text.
fn follow_lines(name: &str, own_line: OwnLine) -> Course {
    const LINES: &[&str] = &[
        "Limit: 10",
        "Limit: 20",
        "Owner: Ann",
        "Owner: Bob",
        "Status: open",
        "Status: done",
    ];
    let mut rng = Rng::new(name);
    let mut course = Course::default();
    while course.comments() < FOLLOWED {
        // Each line, and whether it is the anchored one.
        let mut lines: Vec<(String, bool)> = Vec::new();
        for part in 0..rng.pick(3..7) {
            lines.push((format!("## Part {part}"), false));
            for _ in 0..rng.pick(1..4) {
                lines.push((rng.of(LINES).unwrap().to_string(), false));
            }
        }
        let others: Vec<usize> = (0..lines.len())
            .filter(|&i| LINES.contains(&lines[i].0.as_str()))
            .collect();
        let own = rng.of(&others).unwrap();
        let others: Vec<usize> = others.into_iter().filter(|&i| i != own).collect();
        let copy = rng.of(&others).unwrap();
        lines[copy].0 = lines[own].0.clone();
        lines[own].1 = true;

        let removed_in = removed_in(&mut rng);
        let (mut texts, mut spans) = (Vec::new(), Vec::new());
        for i in 0..=COMMITS {
            let own = lines.iter().position(|line| line.1);
            // The first text is the one that the comment is made on.
            if i > 0 && i - 1 == removed_in && own_line != OwnLine::Kept {
                let own = own.unwrap();
                match own_line {
                    OwnLine::Extended => lines[own] = (format!("{}0 or so", lines[own].0), false),
                    _ => _ = lines.remove(own),
                }
            } else if i > 0 {
                let line = (rng.of(LINES).unwrap().to_string(), false);
                if rng.pick(0..2) == 0 {
                    lines.insert(rng.pick(0..own.unwrap_or(lines.len() - 1) + 1), line);
                } else {
                    let at = rng.pick(0..lines.len());
                    if !lines[at].1 {
                        lines[at] = line;
                    }
                }
            }
            let mut text = String::new();
            let mut span = None;
            for (line, is_own) in &lines {
                if *is_own {
                    span = Some(text.len()..text.len() + line.len());
                }
                text.push_str(line);
                text.push_str("\n\n");
            }
            text.pop();
            texts.push(text);
            spans.push(span);
        }
        course.follow(&texts, &spans);
    }
    course
}

/// The columns are those of [`Course::row`].
///
/// What ends on other text is mostly a comment on a whole line. That often happens in a
/// single commit, where the line moves and another copy of it is closer to where it was.
/// One that is stale is only attached to such a copy if that gets to its old offsets, if it is
/// the only one left, or after the comment was orphaned in between.
const OVER_COMMITS: &str = "\
| Short paragraphs, any words edited | 1000 | 2 | 0 | 998 | 1 | 1 | 0 | 3482 | 998 |
| Short paragraphs, words nearby edited | 1000 | 6 | 0 | 994 | 1 | 5 | 0 | 5923 | 994 |
| Short paragraphs, words nearby edited, anchored text removed | 1000 | 3 | 0 | 0 | 183 | 807 | 10 | 3965 | 0 |
| Short paragraphs, words nearby edited, its paragraph removed | 1000 | 7 | 0 | 0 | 147 | 853 | 0 | 3975 | 0 |
| Long paragraphs, any words edited | 1000 | 0 | 0 | 1000 | 0 | 0 | 0 | 2993 | 1000 |
| Long paragraphs, words nearby edited | 1000 | 0 | 0 | 1000 | 0 | 0 | 0 | 5950 | 1000 |
| Long paragraphs, words nearby edited, anchored text removed | 1000 | 0 | 0 | 0 | 148 | 838 | 14 | 4004 | 0 |
| Long paragraphs, words nearby edited, its paragraph removed | 1000 | 0 | 0 | 0 | 152 | 848 | 0 | 3953 | 0 |
| Short paragraphs and moved, any words edited | 1000 | 2 | 0 | 998 | 0 | 2 | 0 | 4961 | 998 |
| Short paragraphs and moved, words nearby edited | 1000 | 17 | 2 | 983 | 1 | 16 | 0 | 5896 | 983 |
| Short paragraphs and moved, words nearby edited, anchored text removed | 1000 | 16 | 2 | 0 | 197 | 789 | 14 | 3999 | 0 |
| Short paragraphs and moved, words nearby edited, its paragraph removed | 1000 | 5 | 0 | 0 | 160 | 839 | 1 | 4004 | 0 |
| Long paragraphs and moved, any words edited | 1000 | 1 | 0 | 999 | 0 | 1 | 0 | 4742 | 999 |
| Long paragraphs and moved, words nearby edited | 1000 | 3 | 0 | 997 | 0 | 3 | 0 | 5957 | 997 |
| Long paragraphs and moved, words nearby edited, anchored text removed | 1000 | 2 | 0 | 0 | 161 | 829 | 10 | 4059 | 0 |
| Long paragraphs and moved, words nearby edited, its paragraph removed | 1000 | 5 | 0 | 0 | 130 | 870 | 0 | 4042 | 0 |
| Repeated lines, others edited and moved | 1000 | 75 | 70 | 733 | 0 | 65 | 202 | 3772 | 733 |
| … and the anchored one extended | 1000 | 28 | 26 | 0 | 538 | 245 | 217 | 3148 | 0 |
| … and the anchored one removed | 1000 | 25 | 19 | 0 | 12 | 403 | 585 | 3238 | 0 |
";

#[test]
fn counts_over_several_commits() {
    let mut courses: Vec<Box<dyn Fn() -> String + Send>> = Vec::new();
    for is_moved in [false, true] {
        for (paragraphs, words) in [("Short paragraphs", SHORT), ("Long paragraphs", LONG)] {
            for (edits, edited) in EDITS {
                let moved = if is_moved { " and moved" } else { "" };
                let (name, words) = (format!("{paragraphs}{moved}, {edits}"), words.clone());
                courses.push(Box::new(move || {
                    follow_comments(&name, &words, edited, is_moved).row(&name)
                }));
            }
        }
    }
    for (name, own_line) in [
        ("Repeated lines, others edited and moved", OwnLine::Kept),
        ("… and the anchored one extended", OwnLine::Extended),
        ("… and the anchored one removed", OwnLine::Removed),
    ] {
        courses.push(Box::new(move || follow_lines(name, own_line).row(name)));
    }
    let all: String = std::thread::scope(|scope| {
        let threads: Vec<_> = courses.into_iter().map(|c| scope.spawn(c)).collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    println!("{all}");
    assert_eq!(all, OVER_COMMITS, "the outcomes changed:\n{all}");
}
