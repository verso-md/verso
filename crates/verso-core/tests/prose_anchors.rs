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

/// What each commit edits, by the number of words in a paragraph.
const COURSES: &[(&str, Range<usize>, Edited)] = &[
    ("Short paragraphs, any words edited", SHORT, Edited::Any),
    ("Short paragraphs, words nearby edited", SHORT, Edited::Near),
    (
        "… and the anchored text removed",
        SHORT,
        Edited::NearAndTextRemoved,
    ),
    (
        "… and its paragraph removed",
        SHORT,
        Edited::NearAndParagraphRemoved,
    ),
    ("Long paragraphs, any words edited", LONG, Edited::Any),
    ("Long paragraphs, words nearby edited", LONG, Edited::Near),
    (
        "… and the anchored text removed",
        LONG,
        Edited::NearAndTextRemoved,
    ),
    (
        "… and its paragraph removed",
        LONG,
        Edited::NearAndParagraphRemoved,
    ),
];

/// Follow comments on one to three words.
fn follow_comments(name: &str, words: &Range<usize>, edited: Edited) -> Course {
    let mut rng = Rng::new(&format!("{name} {words:?}"));
    let mut course = Course::default();
    while course.comments() < FOLLOWED {
        let mut paragraphs: Vec<Vec<Word>> = (0..rng.pick(3..7))
            .map(|_| {
                let words = 0..rng.pick(words.clone());
                words.map(|_| (rng.of(WORDS).unwrap(), false)).collect()
            })
            .collect();
        let own = rng.pick(0..paragraphs.len());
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
            let (text, span) = render(&paragraphs);
            texts.push(text);
            spans.push(span);
        }
        course.follow(&texts, &spans);
    }
    course
}

/// The columns are those of [`Course::row`].
const OVER_COMMITS: &str = "\
| Short paragraphs, any words edited | 1000 | 2 | 0 | 998 | 0 | 2 | 0 | 3512 |
| Short paragraphs, words nearby edited | 1000 | 4 | 0 | 996 | 0 | 4 | 0 | 5924 |
| … and the anchored text removed | 1000 | 2 | 0 | 0 | 160 | 830 | 10 | 4020 |
| … and its paragraph removed | 1000 | 3 | 0 | 0 | 154 | 845 | 1 | 3993 |
| Long paragraphs, any words edited | 1000 | 0 | 0 | 1000 | 0 | 0 | 0 | 3000 |
| Long paragraphs, words nearby edited | 1000 | 0 | 0 | 1000 | 0 | 0 | 0 | 5941 |
| … and the anchored text removed | 1000 | 1 | 0 | 0 | 147 | 846 | 7 | 3993 |
| … and its paragraph removed | 1000 | 1 | 0 | 0 | 146 | 853 | 1 | 3996 |
";

#[test]
fn counts_over_several_commits() {
    let all: String = std::thread::scope(|scope| {
        let threads: Vec<_> = COURSES
            .iter()
            .map(|(name, words, edited)| {
                scope.spawn(move || follow_comments(name, words, *edited).row(name))
            })
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    println!("{all}");
    assert_eq!(all, OVER_COMMITS, "the outcomes changed:\n{all}");
}
