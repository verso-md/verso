# remotes: share, push, pull

A commit is local. Readers of the share URL see only what you have pushed.

## Publish a document

```
verso share doc.md --server https://vso.pub
```

`share` registers the document on the server, saves it as remote `origin`,
and prints the share URL. With no server given it uses the existing remote,
then `VERSO_SERVER`, then `default_server` in `~/.verso/config.toml`, then
https://vso.pub. Falling back to either of the last two asks first; pass
`--yes` when stdin is not a terminal.

User-level servers live in `~/.verso/config.toml`, and a name can stand in
for a URL in `share`:

```
default_server = "https://vso.pub"

[servers]
team = "https://verso.example.com"
```

```
verso share doc.md --server team
```

## Delete a shared document

```
verso unshare doc.md
```

This deletes the document from the server, for everyone, and asks first. Your
file and its history stay, and so do copies that other people have pulled.

Only whoever shared a document can delete it. `share` saves a secret for that,
the owner key, in `~/.verso/owner-keys.jsonl`. Nobody can recover a lost key, so
back the file up, and add its lines to the same file on another computer to
delete documents from there. Don't pass it on.

Documents that were shared with an older verso, or on a server without owner
keys, have no key, so `unshare` can't delete them.

## Send and fetch changes

```
verso push doc.md
verso pull doc.md
verso pull https://vso.pub/d/<doc-id>/doc
```

Push after every change you want others to see: commits, and comments,
replies, resolves and suggestions too. `verso serve --sync` does both on its
own: after each commit, and on an interval, which also picks up comment-only
changes. While the file has uncommitted edits and the remote has new
revisions, syncing waits in both directions, so your comments and commits
aren't sent either; commit to continue. A merge conflict holds up both
directions too, until you merge by hand.

`pull` with a share URL finds the local copy, or downloads it to `~/verso/`
(or the configured verso home) the first time.

A share URL with `?rev=<id>` is a link to that one revision. `push` and `pull`
ignore the `rev`: `pull` fetches the latest revision as usual. Then
`verso show doc.md <id>` prints the one in the link, if it was pushed. After a
first download, use the path that `pull` printed instead of `doc.md`.

## Remote config

```
verso remote doc.md list
verso remote doc.md add backup https://verso.example.com --doc-id <doc-id>
verso push doc.md backup
verso remote doc.md remove backup
```

Remotes are stored in `.verso.<stem>/config.toml`. The default remote is
`origin`.

## When it fails

- `remote 'origin' not found`: the document was never shared. Run
  `verso share doc.md --server <url>`, or, if it already exists on a server,
  `verso remote doc.md add origin <url> --doc-id <doc-id>`.
- `push rejected`: someone else pushed first. See `verso guide merge`.
- `Diverged` after pull: merge the remote revision, then push. See
  `verso guide merge`.
