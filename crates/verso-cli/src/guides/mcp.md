# mcp: read and review from an AI app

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

- `read`: the document's blocks, each with a token
- `comment`: comment on a block, some text or the whole document, or reply
- `suggest`: suggest a replacement or a deletion
- `list_annotations`: comment threads and suggestions, with their IDs
- `status`: revision, uncommitted changes, open comments and suggestions
- `guide`: these notes

All but `guide` take the `path` of a `.md` file, absolute or relative to the
directory the server was started in. No tool changes the document's text.

## Reviewing a document

1. `list_annotations`, so as not to repeat what has been said. `token` is the
   block a comment or suggestion is on, as in `read`.
2. `read`. It returns the first 50 blocks. While the result has a
   `next_offset`, pass that as `offset` for more. `grep` finds text.
3. `suggest` where you know the better text, `comment` where you don't. Pass
   the block's token as `anchor`, or the words you mean as `exact`.

A block with `cut: true` has more text than was returned. Pass a larger
`max_block_chars` to get all of it before you replace the block.

Comments and suggestions stay on this machine until the user runs
`verso push doc.md`, unless the verso daemon is syncing the document.

## Errors

An error has a `code` and a `message`. Nothing was written. If `exact` didn't
match one place, `candidates` has the matches, or the closest blocks if there
are any, with their tokens.

- `no_match`: the text or block isn't there. Read again; the document may have
  changed.
- `ambiguous`: `exact` occurs more than once. Pass the `occurrence` of the
  candidate you mean, or a longer `exact`. Don't pass its token instead: that is
  for the whole block.
- `dirty_working_copy`: comments can't be anchored while there are uncommitted
  changes. The user has to run `verso commit doc.md`.
- `not_a_document`: the file isn't tracked by verso. The user can run
  `verso new doc.md` on it.
- `busy`, `working_copy_changed`: another program was using the document. Try
  again.

## Who the comments are by

By default, the same author as for commands. To say which agent wrote them, or
to give the agent an identity of its own, add one of these to `args`:

```
verso mcp --agent claude
verso mcp --author "Review Bot <bot@example.com>"
```
