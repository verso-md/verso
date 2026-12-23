//! `verso guide [<topic>]`: short workflow notes compiled into the binary, so
//! the text always matches the installed version. Each topic is a Markdown
//! file under `src/guides/`.

use anyhow::{bail, Result};

pub(crate) struct Topic {
    pub name: &'static str,
    pub summary: &'static str,
    pub body: &'static str,
}

pub(crate) const TOPICS: &[Topic] = &[
    Topic {
        name: "remotes",
        summary: "share, push, pull, remote config, user-level servers",
        body: include_str!("guides/remotes.md"),
    },
    Topic {
        name: "anchors",
        summary: "--quote vs --anchor vs --line, and what attached, stale and orphaned mean",
        body: include_str!("guides/anchors.md"),
    },
    Topic {
        name: "review",
        summary: "comments, replies, suggestions, apply/reject, resolve",
        body: include_str!("guides/review.md"),
    },
    Topic {
        name: "merge",
        summary: "fast-forward rejections, pull -> merge -> push, auto-merge",
        body: include_str!("guides/merge.md"),
    },
    Topic {
        name: "mcp",
        summary: "the MCP server for AI apps: setup, tools, errors",
        body: include_str!("guides/mcp.md"),
    },
];

/// The hint appended to errors that a guide topic explains.
pub(crate) fn hint(topic: &str) -> String {
    debug_assert!(
        TOPICS.iter().any(|t| t.name == topic),
        "unknown guide topic {topic}"
    );
    format!("see: verso guide {topic}")
}

fn topic_list() -> String {
    let width = TOPICS.iter().map(|t| t.name.len()).max().unwrap_or(0);
    TOPICS
        .iter()
        .map(|t| format!("  {:width$}  {}\n", t.name, t.summary))
        .collect()
}

pub(crate) fn run(topic: Option<&str>) -> Result<()> {
    if topic.is_none() {
        println!("Usage: verso guide <topic>\n");
    }
    print!("{}", text(topic)?);
    Ok(())
}

/// The text of a topic, or the list of topics.
pub(crate) fn text(topic: Option<&str>) -> Result<String> {
    match topic {
        None => Ok(format!("Topics:\n{}", topic_list())),
        Some(name) => match TOPICS.iter().find(|t| t.name == name) {
            Some(t) => Ok(t.body.to_string()),
            None => bail!(
                "unknown guide topic '{}'. Topics:\n{}",
                name,
                topic_list().trim_end()
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::Parser;

    /// Split a command line the way a POSIX shell would for the simple
    /// quoting the guides use: single and double quotes, no escapes.
    fn split_words(line: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut cur = String::new();
        let mut in_word = false;
        let mut quote: Option<char> = None;
        for c in line.chars() {
            match quote {
                Some(q) if c == q => quote = None,
                Some(_) => cur.push(c),
                None if c == '"' || c == '\'' => {
                    quote = Some(c);
                    in_word = true;
                }
                None if c.is_whitespace() => {
                    if in_word {
                        words.push(std::mem::take(&mut cur));
                        in_word = false;
                    }
                }
                None => {
                    cur.push(c);
                    in_word = true;
                }
            }
        }
        assert!(quote.is_none(), "unbalanced quote in: {line}");
        if in_word {
            words.push(cur);
        }
        words
    }

    /// Every command a guide shows: each `verso ...` line inside a fenced
    /// code block, and each inline code span in the prose that starts with
    /// `verso `. Placeholders like `<url>` become a dummy word in both, so a
    /// placeholder is never read as a flag or subcommand.
    fn guide_commands(body: &str) -> Vec<String> {
        let mut in_fence = false;
        let mut out = Vec::new();
        for line in body.lines() {
            if line.trim_start().starts_with("```") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence {
                if line.trim_start().starts_with("verso ") {
                    out.push(fill_placeholders(line.trim()));
                }
                continue;
            }
            for (i, span) in line.split('`').enumerate() {
                if i % 2 == 1 && span.starts_with("verso ") {
                    out.push(fill_placeholders(span));
                }
            }
        }
        assert!(!in_fence, "unclosed code fence");
        out
    }

    /// Replace each `<...>` placeholder with `x`. Panics on an unclosed `<`,
    /// which would otherwise swallow the rest of the command unchecked.
    fn fill_placeholders(cmd: &str) -> String {
        let mut out = String::new();
        let mut in_placeholder = false;
        for c in cmd.chars() {
            match c {
                '<' => {
                    in_placeholder = true;
                    out.push('x');
                }
                '>' if in_placeholder => in_placeholder = false,
                _ if in_placeholder => {}
                _ => out.push(c),
            }
        }
        assert!(!in_placeholder, "unclosed `<` placeholder in: {cmd}");
        out
    }

    #[test]
    fn every_guide_command_parses() {
        // `every_topic_has_commands_and_a_heading` checks each topic shows
        // at least one command, so this can't pass vacuously.
        for topic in TOPICS {
            for line in guide_commands(topic.body) {
                let words = split_words(&line);
                if let Err(e) = Cli::try_parse_from(&words) {
                    panic!("guide '{}': `{}` does not parse:\n{}", topic.name, line, e);
                }
            }
        }
    }

    /// The parse check above must reject flags the CLI doesn't have.
    #[test]
    fn parse_check_rejects_unknown_flags() {
        assert!(Cli::try_parse_from(split_words("verso push doc.md --assets all")).is_err());
        assert!(Cli::try_parse_from(split_words("verso pull doc.md --assets recent:2")).is_ok());
        assert!(Cli::try_parse_from(split_words("verso comment doc.md add x --bogus")).is_err());
    }

    #[test]
    fn every_topic_has_commands_and_a_heading() {
        for topic in TOPICS {
            assert!(
                topic.body.starts_with(&format!("# {}", topic.name)),
                "guide '{}' should start with its heading",
                topic.name
            );
            assert!(
                !guide_commands(topic.body).is_empty(),
                "guide '{}' shows no commands",
                topic.name
            );
        }
    }

    #[test]
    fn guide_cross_references_name_real_topics() {
        for topic in TOPICS {
            for (i, _) in topic.body.match_indices("verso guide ") {
                let rest = &topic.body[i + "verso guide ".len()..];
                // `verso guide <topic>` is a placeholder, not a reference.
                if rest.starts_with('<') {
                    continue;
                }
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_lowercase())
                    .collect();
                assert!(
                    TOPICS.iter().any(|t| t.name == name),
                    "guide '{}' refers to unknown topic '{}'",
                    topic.name,
                    name
                );
            }
        }
    }

    #[test]
    fn unknown_topic_errors_and_lists_topics() {
        let err = run(Some("nope")).unwrap_err().to_string();
        assert!(err.contains("unknown guide topic 'nope'"), "{err}");
        for t in TOPICS {
            assert!(err.contains(t.name), "{err}");
        }
    }

    #[test]
    fn known_topics_print() {
        for t in TOPICS {
            run(Some(t.name)).unwrap();
        }
        run(None).unwrap();
    }

    #[test]
    #[should_panic(expected = "unclosed `<` placeholder")]
    fn fill_placeholders_rejects_unclosed_placeholder() {
        fill_placeholders("verso push <file --assets all");
    }

    #[test]
    fn split_words_handles_quotes() {
        assert_eq!(
            split_words(r#"verso comment doc.md add "a b" --quote 'c "d"'"#),
            vec!["verso", "comment", "doc.md", "add", "a b", "--quote", "c \"d\""]
        );
    }
}
