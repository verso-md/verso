# anchors: where a comment or suggestion attaches

Anchors point into the committed (HEAD) text, not your unsaved edits.
`comment add` with `--anchor`, `--quote` or `--line` refuses to run while the
working copy has uncommitted changes, so commit first. `suggest create` reads
HEAD and ignores the working copy.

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
  second of three identical blocks. Pass it to `--anchor`, without the
  brackets.

## --quote, --anchor or --line

`comment add` and `suggest create` take the same targets:

```
verso comment doc.md add "Needs a source" --quote "grew 40% last year"
verso comment doc.md add "Split this up?" --anchor 3f9a12cd
verso comment doc.md add "Which one?" --quote "the service" --occurrence 2
verso comment doc.md add "Rewrite this paragraph" --line 12
verso comment doc.md add "General note on the draft"
```

- `--quote TEXT` anchors to the span matching TEXT. It may span paragraphs.
  Copy TEXT from the Markdown source; only whitespace, such as line breaks,
  may differ. That includes paragraph breaks: `beta gamma` can match the end of
  one paragraph and the start of the next, and a suggestion made that way joins
  them. When TEXT occurs more than once, the error lists the matches, each
  with the token of its block; pick one with `--occurrence N` (1-based). Prefer `--quote`: it pins the
  words you mean.
- `--anchor TOKEN` anchors to all of the block with that token.
- `--line N` anchors to all of line N (1-based, must not be blank).
- None of them: a document-level comment with no anchor. A suggestion needs
  one.

A suggestion replaces exactly the text it is anchored to:

```
verso suggest doc.md create --quote "grew 40%" "grew 38%"
verso suggest doc.md create --anchor 3f9a12cd "New text for the whole block"
verso suggest doc.md create --line 12 "Replacement text for line 12"
verso suggest doc.md create --line 13 --delete
```

A block's text has no list marker, task checkbox or code fence, so leave them
out of the replacement too. `verso read --json` shows it. To delete a list
item with its marker, use `--line`. A suggestion can't include a code fence
line. Put `--` before a replacement that starts with a dash:

```
verso suggest doc.md create --line 14 -- "- New item"
```

## When nothing matches

Nothing is written, and verso doesn't guess. If TEXT isn't there, the error
lists up to 5 blocks that come close, each with its token, line and text: check
the wording, then retry with the right quote or with `--anchor`. If a token
isn't there, its block has changed since, or identical blocks were added or
removed: read the document again for current tokens.

## Anchor states

After each commit or merge, verso re-anchors every open comment and pending
suggestion against the new text:

- **attached**: the anchored text was found. No tag in `comment list`.
- **stale** (`[STALE]`): found, but it may not be the same text any more. The
  text changed noticeably, it is now part of a longer word or number (`10` in
  `100`), the text on both sides of it changed, or it may be in another cell of
  a table. Check that the comment still applies. A stale suggestion cannot be
  applied.
- **orphaned** (`[ORPHANED]`): the text was removed or can't be located. The
  comment keeps its original quote; nothing is deleted. An orphaned
  suggestion cannot be applied.

```
verso comment doc.md list
```

A change on one side of the text, or to other paragraphs, doesn't normally make
an annotation stale. Moving the paragraph it is in doesn't either. Formatting
the text does, as in `**10**`, because that changes both sides.

In a table, the `|` and the padding around a cell don't count, so aligning the
columns keeps annotations attached. So do most changes to one other row or cell.
An annotation usually becomes stale if its row is moved away from the rows next
to it, or if a column is added, removed or moved.

A stale annotation keeps the quote it had when it was last attached, as an
orphaned one does. Each commit is compared with that quote and the text around
it, so it usually stays stale until the edit is undone. If the quote is in the
document several times, it is only attached again at the position where it was,
because another copy could be the wrong one. So it stays stale if the edit is
undone after the text has moved. Other edits can still change it: it becomes
orphaned if its text moves far away, and it can be attached to another copy of
the quote if that is the only one left, or moves to exactly the old position.
Once orphaned, it can also be attached to any copy of the quote that a later
commit has. If a stale comment still applies, make a new one on the current
text, or leave it. Resolve it once it is dealt with. Reject a stale or orphaned
suggestion, and make a new one.

Each copy of a document keeps its own anchors. A pull or merge that brings
several revisions re-anchors to each of them in turn, so small edits don't count
together, and the result is the same as in the copy where they were committed
one by one. An annotation can still be stale in one copy and attached in
another if there are merges in between, as those have two sides, or if it was
made on text that wasn't committed yet.
