# anchors: where a comment or suggestion attaches

Anchors point into the committed (HEAD) text, not your unsaved edits.
`comment add --quote` and `--line` refuse to run while the working copy has
uncommitted changes, so commit first. `suggest create` reads HEAD and
ignores the working copy.

## Finding the text

`verso read` prints the working copy, or just the part you need:

```
verso read doc.md --grep "last year" --anchors
verso read doc.md --offset 20 --limit 10 --max-block-chars 200
verso read doc.md --json
```

- `--json` gives each block's line range (`start_line`, `end_line`) for
  `--line`, and its text to copy into `--quote`. The lines are right for
  anchoring only if `modified` is false.
- `--anchors` prints a token such as `[3f9a12cd]` before each heading,
  paragraph, list item, code block, table row, HTML block and front matter.
  A token names a block by its text: it stays the same while other blocks
  change, and is gone once its own block is edited. `[3f9a12cd.2of3]` is the
  second of three identical blocks. `comment` and `suggest` don't take tokens
  yet.

## --quote or --line

```
verso comment doc.md add "Needs a source" --quote "grew 40% last year"
verso comment doc.md add "Which one?" --quote "the service" --occurrence 2
verso comment doc.md add "Rewrite this paragraph" --line 12
verso comment doc.md add "General note on the draft"
```

- `--quote TEXT` anchors to the exact span matching TEXT. It may span
  paragraphs. When TEXT occurs more than once, the error lists the matches;
  pick one with `--occurrence N` (1-based). Prefer `--quote`: it pins the
  words you mean, not a whole line.
- `--line N` anchors to all of line N (1-based, must not be blank).
- Neither: a document-level comment with no anchor.

Suggestions anchor by line only:

```
verso suggest doc.md create --line 12 "Replacement text for line 12"
verso suggest doc.md create --line 13 --delete
```

## Anchor states

After each commit or merge, verso re-anchors every open comment and pending
suggestion against the new text:

- **attached**: the anchored text was found. No tag in `comment list`.
- **stale** (`[STALE]`): found, but the text changed noticeably. Check that
  the comment still applies. A stale suggestion cannot be applied.
- **orphaned** (`[ORPHANED]`): the text was removed or can't be located. The
  comment keeps its original quote; nothing is deleted. An orphaned
  suggestion cannot be applied.

```
verso comment doc.md list
```

A stale or orphaned suggestion stays pending. Restoring the original text
and committing can re-attach it; otherwise reject it and make a new one.
