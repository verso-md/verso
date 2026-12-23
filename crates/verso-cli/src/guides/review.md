# review: comments, replies, suggestions

Comments and suggestions are stored next to the document, not in its text.
On a shared document, run `verso push doc.md` afterwards so others see them.

## Comments

```
verso comment doc.md add "Needs a source" --quote "grew 40% last year"
verso comment doc.md list
verso comment doc.md list --all
verso comment doc.md add "Added one in the footnote" --reply-to 3f9a2c1b
verso comment doc.md resolve 3f9a2c1b
```

- `list` shows open comments; `--all` includes resolved ones. Each entry
  starts with the comment ID. A unique prefix is enough for `--reply-to` and
  `resolve`.
- Replies have no anchor of their own, so `--reply-to` can't be combined
  with `--quote`, `--anchor` or `--line`.
- Resolve the thread's top comment when the point is addressed.
- `working copy has uncommitted changes` from `--quote`, `--anchor` or
  `--line`: anchors point into HEAD. Commit (or discard your edits), then
  retry.

See `verso guide anchors` for `--quote` vs `--anchor` vs `--line`.

## Suggestions

```
verso suggest doc.md create --quote "grew 40%" "grew 38%"
verso suggest doc.md create --anchor 3f9a12cd "New text for the whole block"
verso suggest doc.md create --line 12 "Replacement text for line 12"
verso suggest doc.md create --line 13 --delete
verso suggest doc.md list
verso suggest doc.md list --all
verso suggest doc.md apply 9c41e07d --commit
verso suggest doc.md reject 9c41e07d --reason "Too informal"
```

- `create` takes exactly one of `--quote`, `--anchor` and `--line`, and
  replaces just that text.
- `apply` accepts the suggestion and rewrites the working copy. Without
  `--commit` the change is left uncommitted; run `verso commit doc.md`.
- Applying a suggestion marks other pending suggestions on the same text as
  not applicable.
- Suggestion IDs take a prefix of at least 8 characters.

## When it fails

- `not found in HEAD`: nothing was written. If the text was changed, the error
  lists the closest blocks. See `verso guide anchors`.
- `anchor is stale` / `anchor is orphaned` on apply: the text, or the text on
  both sides of it, changed since the suggestion was made. Reject it and
  suggest again against the current text.
- `anchor revision ... does not match current HEAD` on apply: the suggestion
  targets a different revision. Reject it and suggest again against HEAD.
- `is ambiguous ... commit first` on apply: the text occurs more than once,
  and with uncommitted changes the suggestion's position can't tell which one
  is meant. Commit, check which one the suggestion is on, then apply.
- `uncommitted changes affect its anchored text` on apply: they may have
  changed or moved it. Undo them, or reject the suggestion and suggest again.
  Don't just commit and retry: the suggestion can end up on other text.
- `already resolved` / `not pending`: someone acted on it first. Run
  `verso pull doc.md` to see the current state.
