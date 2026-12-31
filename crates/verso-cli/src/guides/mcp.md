# mcp: create, read, review and edit from an AI app

`verso mcp` is an MCP server on stdin and stdout, for AI apps that can't run
commands. The app starts it; add it to the app's MCP config:

```json
{
  "mcpServers": {
    "verso": { "command": "verso", "args": ["mcp"] }
  }
}
```

An app that can run commands can use the `verso` command line instead.

## Tools

- `create`: create a document with its text, or start tracking a Markdown file
- `read`: the document's blocks, each with a token
- `comment`: comment on a block, some text or the whole document, or reply
- `suggest`: suggest a replacement or a deletion
- `list_annotations`: comment threads and suggestions, with their IDs
- `edit`: change the text and commit it as one revision
- `accept`, `reject`: decide on a suggestion. `accept` commits it
- `resolve`: resolve a comment thread
- `log`: the revisions, from HEAD back
- `status`: revision, uncommitted changes, open comments and suggestions
- `guide`: these notes

All but `guide` take the `path` of a `.md` file, absolute or relative to the
directory the server was started in. It can also be the document's share URL, if
there is a copy on this machine; nothing is downloaded. If the URL names a
revision (`?rev=<id>`, with at least the first 8 characters of the ID), that has
to be HEAD. `read` returns the file's current text even then: `modified: true`
means that it has uncommitted changes, which aren't in that revision.

For `create`, `path` can't be a URL.

Only `edit` and `accept` change the text of a document. These two, `reject` and
`resolve` are marked as destructive, as they do more than add something, and the
tools that change nothing as read-only, so that the app can ask before it runs
them.

## Creating a document

When the user asks for something to keep or share, such as a memo, plan, spec or
report, make it a document, unless they name another tool or format. An answer
that belongs in the chat isn't one, and nor are a code repo's own files.

- New: `create` with the whole `text`, and a `path` that ends in `.md`. Missing
  directories are made. If the user didn't say where, choose a sensible place,
  and tell them the `path` in the result.
- From a Markdown file that is there already: `create` with its `path` only. It
  keeps its text; only details such as trailing spaces are normalized.

`create` never overwrites a file or a document. The first revision is by the same
author as other changes. If it fails, nothing is left behind.

A new document stays on this computer. Sharing it is for the user to decide:
suggest `verso share doc.md` only if they want others to see it.

## Reviewing a document

1. `list_annotations`, so as not to repeat what has been said. `token` is the
   block a comment or suggestion is on, as in `read`.
2. `read`. It returns the first 50 blocks. While the result has a
   `next_offset`, pass that as `offset` for more. `grep` finds text.
3. `suggest` where you know the better text, `comment` where you don't. Pass
   the block's token as `anchor`, or the words you mean as `exact`.

A block with `cut: true` has more text than was returned. Pass a larger
`max_block_chars` to get all of it before you replace the block.

## Editing a document

Use `edit` if the user asked for the change itself, and `suggest` if someone
should decide on it first.

1. `read`, and keep its `head`.
2. `edit` with that as `base`, and up to 100 `edits`. Each has a `replacement`
   and either `anchor` or `exact`. All apply, or none do. With `dry_run: true`
   nothing changes, and you get the `diff`.
3. If it fails, correct the edits that the error lists in `edits`, for example
   with the token of a candidate, and send all of them again.

An empty `replacement` deletes the text. To delete a list item, use `exact` with
its marker (`- Old item`): `anchor` leaves the marker there.

`anchor_changes` in the result of `edit`, also with `dry_run`, and of `accept`
lists the comments and suggestions that the change makes stale or orphaned: `id`,
`type`, `old_state`, `new_state`, and the text it was on as `exact`. Look at it
with `dry_run: true` first: if it isn't empty, replace a smaller part of the
text, so that those words stay. If they have to go, make the edit, and then
`comment` with the ID as `reply_to` to say what happened to them. For a
suggestion, `reject` it, and `suggest` again if it still applies.

`edit` and `accept` refuse while there are uncommitted changes, so as not to
commit someone's unfinished work.

## Closing a review

`list_annotations` gives the IDs. `accept` or `reject` each suggestion the user
decided on, with a `reason` if there is one. `resolve` a comment, by the ID of
the thread's first one, once it is dealt with. A reply's ID is refused.

## Publishing

Revisions, comments and suggestions stay on this machine until the user runs
`verso push doc.md`, unless the verso daemon is syncing the document: then they
are pushed automatically. `auto_push = false` in the document's config stops
that.

## Errors

An error has a `code` and a `message`. If `exact` didn't match one place, nothing
was written, and `candidates` has the matches, or the closest blocks if there
are any, with their tokens.

- `no_match`: the text or block isn't there. Read again; the document may have
  changed.
- `ambiguous`: `exact` occurs more than once. Pass the `occurrence` of the
  candidate you mean, or a longer `exact`. Don't pass its token instead: that is
  for the whole block. An ID, or the `rev` in a share URL, can be cut too short:
  give more of it.
- `edits_failed`: some of the `edits` can't be applied, so none were. The error's
  own `edits` has each of those, with its `index` (from 0), `code`, `message` and
  `candidates`. `overlap` means that two replace some of the same text.
- `head_moved`: there is a newer revision than `base`, or than the one the share
  URL names. Read again, without the revision in the URL. If the one in the URL
  isn't in `log`, it may be newer than this copy: the user can run
  `verso pull doc.md`.
- `dirty_working_copy`: there are uncommitted changes, so comments can't be
  anchored and nothing can be committed. The user has to run
  `verso commit doc.md`, or undo them.
- `not_pending`, `not_active`: the suggestion was already decided on, or the
  comment already resolved.
- `stale_anchor`, `orphaned_anchor`: the text that the suggestion replaces has
  changed since. Reject it, and suggest again if it still applies.
- `already_exists`: there is a document, or a file, where `create` was to make
  one. Use `edit` to change a document. To track a file, leave out `text`. If the
  document's `.md` file is gone, the user has to restore it.
- `no_author`: nobody is configured as the author. The user can set `user.name`
  and `user.email` in git, or add `--author` as below.
- `not_a_document`: the file isn't tracked by verso. If the user wants it to be,
  call `create` with its `path` only. For a share URL: there is no copy on this machine.
  The user can run `verso pull <url>`.
- `busy`, `working_copy_changed`: another program was using the document. Try
  again.

## Who the changes are by

By default, the same author as for commands. To say which agent it was, or
to give the agent an identity of its own, add one of these to `args`:

```
verso mcp --agent claude
verso mcp --author "Review Bot <bot@example.com>"
```

If a result has `author_warning`, the change was recorded as the author saved
in the document, who may not be the user (with `dry_run`, it would be). Tell
them.
