# merge: diverged documents and rejected pushes

## "push rejected" (not a fast-forward)

The server has a revision you don't, usually because someone else pushed
while you worked. Nothing is lost. Commit any edits (`verso commit doc.md`),
then pull:

```
verso pull doc.md
```

- `Fast-forward: ...`: you were only behind (for example, you added a
  comment to an old copy). Push again; there is nothing to merge.
- `Diverged: local <rev> and remote <rev>`: both sides have new revisions.
  Merge the remote one, then push the merge:

```
verso merge doc.md 5e8d21f0aa3c
verso push doc.md
```

Pushing to a remote other than `origin`? Name it in both commands:
`verso pull doc.md backup` and `verso push doc.md backup`.

`pull` refuses to fast-forward over uncommitted edits, since that would
replace them; commit and pull again.

## Merging

```
verso merge doc.md 5e8d21f0aa3c
verso merge doc.md ../colleague-copy/
verso merge doc.md 5e8d21f0aa3c --no-auto-resolve
```

- The argument is a revision ID (a unique prefix of at least 8 characters works), or a directory
  holding another copy of the document.
- Commit first: merge refuses to run with uncommitted changes.
- Every merge produces clean text; there are no conflict markers to edit.
  Overlapping edits are auto-resolved where possible (both inserted, whitespace,
  non-overlapping edits on one line). The rest go to last-writer-wins: the
  revision with the later timestamp keeps its text.
- If both sides changed, to different text, and either added plus removed
  more than 2,000 lines, nothing is combined: the later revision's whole
  document wins, and merge says it replaced the whole document. This applies
  even when the two versions are nearly the same: if both sides make the same
  large reformat and one also fixes a typo, the fix is lost if that side is
  the earlier one.
- `--no-auto-resolve` skips auto-resolution and sends every overlap to
  last-writer-wins.
- The merge revision's author is `verso-merge` and its message is
  `auto-merge`, so two people merging the same pair get the same revision ID.

## Recovering discarded text

When last-writer-wins drops text, merge, bundle-pull and daemon sync print
the losing revision and the command to see it:

```
verso show doc.md 7b2e9a14c0d3
```

Copy back what you need, then commit. Comments anchored to dropped text
become orphaned (see `verso guide anchors`).
