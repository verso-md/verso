# verso CLI Reference v1.0

> Commands, options, configuration, and output of the `verso` command-line client.

**Status:** v1.0
**Date:** 2026-03-10

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD", "SHOULD NOT", "RECOMMENDED", "MAY", and "OPTIONAL" in this document are to be interpreted as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

---

# 1. Scope

This document describes the `verso` CLI: its commands, options, exit codes, environment variables, the per-user configuration file, and output conventions. Requirements here apply to the reference CLI and to other tools that offer a `verso`-compatible command line. They are not part of the document format: a tool can read and write conformant verso documents without implementing any of them.

The document format is defined in the [verso Specification](verso-spec.md), and the server protocol in the [Sync Protocol](verso-protocol.md). References written **spec §N** and **protocol §N** point to those documents. A bare "Section N" refers to this one.

These sections were sections 5.2, 5.3, 22.7, 25, and 26 of the v1.0 specification before it was split, together with the CLI rules from §6.4 (file extension for `verso new`), §8.3.6 (`--no-auto-resolve`), §16.2, §22.5–22.6, and §23.1–23.8 (see Appendix A). Appendix A maps the old section numbers to the new ones.

---

# 2. Invocation

```
verso [global-options] <command> [command-options] [arguments]
```

If no command is given, print usage and exit with code 2.

# 3. Global Options

| Option | Description |
|--------|-------------|
| `--verbose` | Verbose output to stderr |
| `--quiet` | Suppress non-error output |
| `--agent <name>` | Name of the agent running the command for the configured person (Section 8). Overrides `VERSO_AGENT` |
| `--version` | Print `verso <semver>` and exit |
| `--help` | Print help and exit |

`--verbose` and `--quiet` are mutually exclusive (exit code 2 if both given).

# 4. Commands

## `verso new <stem>`

Create a new verso document, or start tracking an existing Markdown file. Creates `<stem>.md` (if it does not already exist) and `.verso.<stem>/` in the current directory. If `<stem>.md` exists, its content becomes the initial revision, which records the assets it references as a commit does (spec §23.3), with the same warnings (Section 15.1), and the file is changed only by canonicalization (spec §3). If the argument ends in `.md`, the extension is stripped before deriving the stem — `verso new notes` and `verso new notes.md` are equivalent.

- `verso new notes` → creates `notes.md` + `.verso.notes/`
- `verso new notes.md` → same as above
- `verso new meeting-2026` → creates `meeting-2026.md` + `.verso.meeting-2026/`

The new store is laid out as spec §6.4 requires. If a file argument has an extension other than `.md` (e.g., `.txt`, `.rst`), implementations MUST reject it with an error. Bare stems without an extension MUST be accepted and MUST be treated as if `.md` were appended.

**Output:** `Created <stem>.md: <rev_id_short>`, or `Now tracking existing file <stem>.md: <rev_id_short>` if `<stem>.md` already existed
**Errors:** `.verso.<stem>/` exists → `error: .verso.<stem>/ already exists in <dir>` (exit 1), leaving the file and the store untouched. Argument has a non-`.md` extension → `error: unsupported file type` (exit 2).

## `verso commit <stem>.md -m <message>`

Create a new revision from the working copy. Canonicalize, compare with HEAD, create revision if different. Asset handling and commit-time warnings are in Section 15.1.

**Output:** `[<rev_id_short>] <message> (as [<agent> for ]<name> <<email>>)`, with the author that the revision is recorded as, or `no changes`. If the message has several lines, the author follows the first one. When a running daemon will push the revision (see "Background sync" under `verso daemon`), also `syncing to <remote>` on stderr; when it would, but the user hasn't allowed uploads, `not syncing to <remote> until you allow it` and the command for that.
**Anchor warnings:** Open comments and pending suggestions are re-anchored to the new revision (spec §14.9). If this makes some stale or orphaned, a warning on stderr for each of the two states says how many, and names them, each with whether it is a comment or a suggestion, its ID, and the text that it was on. Implementations MAY name only the first few of many. Those that were in that state before are not counted. `--quiet` hides these warnings.
**Errors:** No `.verso.<stem>/` → exit 1. No message → exit 2.

## `verso status <stem>.md`

Show current revision, working copy state, comment/suggestion counts. Asset state is reported as described in Section 15.3.

**Output:**
```
On revision: <rev_id_short>
Contributor: [<agent> for ]<name> <<email>>
Message: <last_commit_message>

Next commit as: [<agent> for ]<name> <<email>> (from <source>)
Working copy: <modified|clean|unknown>
Comments: <N> active, <N> resolved
Suggestions: <N> pending, <N> applied
Sync: <on|paused|not uploading|not syncing>. <explanation>
```

The working copy is `modified` if its canonicalized text differs from HEAD's, or if any asset is **new**, **modified** or **de-referenced** (spec §23.7): then `verso commit` records a new revision. A **missing** asset alone leaves it `clean`, as a commit records nothing for it. If the text is unchanged but the assets can't be checked, for example because one can't be read, it is `unknown`.

`Comments` counts threads, not replies. A thread is active or resolved as its first comment is, whatever the status of its replies; if that comment is deleted, the thread is neither. A reply whose thread is missing counts as a thread of its own. The active ones are the `open_comments` of `verso mcp`.

`Next commit as` is the author that Section 8 resolves, unlike `Contributor`, which is that of HEAD. The source is the path of the document's or the global `config.toml`, `author_rules "<path>" in <global config.toml>`, `VERSO_AUTHOR_NAME and VERSO_AUTHOR_EMAIL`, or `git config`. If no author can be resolved, the line is `Next commit as: (none: <reason>)`, and that is not an error. If a write would warn about the saved author (Section 8), so does `verso status`, on stderr.

`Sync` says whether the daemon's background sync (see `verso daemon`) is held back for the document, and why, with the command that changes it:

```
Sync: not uploading. Uploads not allowed yet; run: verso daemon allow plan.md
```

It comes from the document's config and `state.db` alone. `verso status` MUST NOT start the daemon or contact the server for it, so it doesn't tell whether a daemon is running, or how the last sync went. If several reasons apply, it gives the first of these:

| Reason | State | Command |
|--------|-------|---------|
| No remote, or the one it would sync with has no `doc_id` | `not syncing` | `verso share`, with `--remote` unless that remote is `origin` |
| Archived | `not syncing` | `verso open`, for the home page |
| The document was deleted from its server | `not syncing` | |
| Excluded | `paused` | `verso daemon include` |
| The user chose to keep it local | `not uploading`, or `not syncing` if this machine hasn't used the remote | `verso daemon allow` |
| This machine hasn't used the remote | `not syncing` | `verso daemon allow` |
| `auto_push = false`, for the document or the remote | `not uploading` | `verso push`, which sends the changes once; the line names the config that has the setting |
| Uploads wait for consent | `not uploading` | `verso daemon allow` |

Otherwise it is `on`. If the config or `state.db` can't be read, the line is `Sync: unknown (<reason>)`, and that is not an error. A URL in the line MUST NOT show credentials, a query string or a fragment.

**Errors:** The assets can't be checked → the output above without them, then the reason (exit 1).

## `verso log [--limit <n>] [--oneline]`

Walk DAG from HEAD in reverse topological order. Revisions at the same topological depth MUST be ordered by `rev_id` descending (lexicographic).

Asset changes are displayed as described in Section 15.2.

**Default output:** Full revision blocks with metadata.
**`--oneline`:** `<rev_id_short> <message>` per line.

## `verso diff [<rev_a>] [<rev_b>]`

No args: HEAD vs working copy. One arg: `<rev_a>` vs working copy. Two args: `<rev_a>` vs `<rev_b>`.

Output in unified diff format with 3 lines of context. Asset differences are reported as described in Section 15.2.

## `verso read [<stem>.md] [--anchors] [--offset <n>] [--limit <n>] [--max-block-chars <n>] [--grep <text>] [--json]`

Print the current document: the working copy, committed or not. Without options, the output is the file byte for byte. If the working copy has uncommitted changes, a note on stderr says so.

The options work on the document's blocks, in its canonical form (spec §3), parsed as the reader does, with front matter only at the start of the document. A block is a heading, a paragraph, a list item (its own text, without the marker, the task checkbox or nested items), a fenced or indented code block (without the fence lines), a table row (including the header row, but not the delimiter row), an HTML block, or front matter. Paragraphs of a list item after its first are blocks of their own. Blank lines around a block aren't part of it, and what has no text, such as an empty list item or code block, isn't a block. Thematic breaks, link reference definitions and the `[!NOTE]` line of a GitHub alert aren't either.

- `--anchors` prints each block's token, in brackets, on a line of its own before the block's first line (for fenced code, before the opening fence).
- `--grep <text>` keeps only blocks whose text contains `<text>`, ignoring case and treating any run of whitespace as one space, so `<text>` can match across a line break (except in a block quote, where the `>` of the next line is part of the text). What isn't in a block's text, such as the language of a code block or a task checkbox, isn't searched.
- `--offset <n>` skips the first `<n>` blocks, and `--limit <n>` prints at most `<n>`. With `--grep`, they count only the blocks it keeps.
- `--max-block-chars <n>` cuts the text of longer blocks to `<n>` characters (Unicode scalar values) and marks the cut with `… [<m> more characters]`. The token of a cut block is still for the whole block.
- `--json` prints an object instead of text, whether or not the other options are given.

A selected block is printed with the whole lines it is on, so with its list marker or code fences. A blank line separates it from the block printed before it if blocks between them were left out.

**Tokens.** A token is a prefix, at least 8 hex characters, of the SHA-256 of the block's text. It is longer when the texts of two blocks in the document would otherwise share it. When several blocks have the same text, the token also has the block's position among them and their number: `3f9a12cd.2of3`. So a token stays the same when other blocks change, and names nothing once its own block does. When the number of identical blocks changes, their old tokens are an error rather than a guess at which one was meant. Implementations MUST NOT write tokens to the document or the store.

**`--json` output:**

| Field | Value |
|-------|-------|
| `head` | The HEAD revision ID |
| `modified` | Whether the working copy's text has uncommitted changes. Unlike `verso status`, this doesn't check assets |
| `total_blocks` | The number of blocks in the document, whatever the options |
| `matching_blocks` | The number of blocks `--grep` keeps, before `--offset` and `--limit`; without `--grep`, the same as `total_blocks` |
| `blocks` | The selected blocks, in order |

Each block has `index` (the number of blocks before it in the document, so the `--offset` that starts at it), `token`, `kind` (`heading`, `paragraph`, `list_item`, `code`, `table_row`, `html` or `front_matter`), `start_line` and `end_line` (1-based and inclusive, in the canonical text, which is what `--line` counts), `text`, and `cut` (whether `--max-block-chars` cut `text`; the cut isn't marked in `text` itself).

## `verso show <rev_id>`

Display revision metadata and content. Accepts abbreviated IDs (minimum 8 hex chars).

## `verso share <stem>.md [<server>] [--server <server>] [--remote <name>] [--yes] [--no-owner-key]`

Push if needed, then return a shareable URL from the remote. `<server>` is a URL or a `[servers]` name from the global config (Section 9).

`--remote` names the remote to share through (default: `origin`). The value MUST match `[a-zA-Z0-9_-]+` (spec §6.3, "Remotes in `config.toml`"); implementations MUST reject anything else, including URLs, rather than treat it as an unconfigured remote. The positional `<server>` and `--server` both name the server explicitly; implementations MUST reject a command that gives both. A value without `://` is a `[servers]` name (Section 9). A positional URL MUST start with `http://` or `https://` and MAY be any URL on the server, such as a document URL; only its scheme, host, and port are used. `--server` is used as given, so name a server mounted under a path (e.g. `https://host/verso`) with `--server`.

**Already shared.** If the remote is configured with a `doc_id`, `verso share` pushes to it (as `verso push`) instead of creating a new document. If an explicit server (`<server>` or `--server`) names a different server from the remote's `url`, implementations MUST fail without pushing, rather than ignore the requested server. Servers are compared by scheme, host (case-insensitive), port (the scheme's default port if none is given), and path (ignoring a trailing `/`); two URLs that agree on all four name the same server.

**Excluded documents.** Sharing doesn't end an exclusion from background sync (`verso daemon exclude`). `verso share` then says so on stderr, unless `--quiet`.

**Server resolution.** For a remote with no `doc_id` (absent or empty), `verso share` creates a new document (`createDocument`, protocol §3.2) on the first of:

1. An explicit server (`<server>` or `--server`).
2. The remote's configured `url`.
3. The `VERSO_SERVER` environment variable, unless empty or only whitespace.
4. The global config's `default_server` (Section 9), unless empty.
5. The built-in default server, `https://vso.pub`.

This is the order in Section 10.

Before uploading, implementations SHOULD print the resolved server and the rule that selected it (e.g. `Server: https://vso.pub (built-in default)`) to stderr, unless `--quiet` is given.

Before it creates a document, and before it asks for the confirmation below, `verso share` also prints to stderr, unless `--quiet` is given, the author that Section 8 resolves and its source (e.g. `Next commit as: Alice <alice@work.example> (from .verso.plan/config.toml)`), with any warning about it, and that anyone with the link can see the names and emails of all the document's contributors. If no author can be resolved, it leaves the author out and shares the document all the same.

**Confirmation for the default server.** Sharing makes a document readable by anyone with the URL, so publishing to a default server (rule 4 or 5) when nothing more specific selected one MUST NOT happen silently:

- With `--yes` (`-y`), implementations MUST proceed without asking.
- Otherwise, if stdin and stderr are both terminals, implementations MUST ask for confirmation naming the server (e.g. `Publish <stem>.md publicly to https://vso.pub? [y/N]`) and proceed only on an affirmative answer (`y` or `yes`, case-insensitive). Any other answer, including an empty one, declines.
- Otherwise (stdin or stderr is not a terminal), implementations MUST fail with an error that names `--yes` and `--server`.

Servers chosen by rules 1–3 are explicit choices and MUST NOT prompt. `--quiet` MUST NOT skip the confirmation. A declined or failed confirmation MUST exit with a non-zero status, MUST upload nothing, and MUST NOT write or change remote configuration.

After the document is created, implementations MUST record the server URL and returned `doc_id` in the remote (spec §6.3). If the returned `doc_id` is not valid (protocol §3.1), they MUST instead fail without writing the remote, and the error SHOULD say that the document was created and that sharing again would create another. If the returned `head` is missing or isn't the revision sent (protocol §3.2), they MUST write the remote and then fail, so that sharing again pushes to the same document. If the remote already existed without a `doc_id`, its `url` is replaced by the server the document was created on.

**Owner key.** If the server has owner keys (protocol §3.6), `verso share` makes one for each document it creates, so that the user can delete the document later with `verso unshare`. It asks the server first, saves the key, and only then creates the document. It then says on stderr where the key is, unless `--quiet` is given, or that the server doesn't have owner keys, also with `--quiet`.

- If the key can't be saved, or the server can't say whether it has owner keys, implementations MUST fail without sharing anything, and the error MUST say so. With `--no-owner-key`, the document is shared without a key, and can't be deleted with `verso unshare`.
- If the reply to an earlier `verso share` was lost, the next one for the same file to the same server finds the document by its key, and pushes to it instead of creating another (protocol §3.6). Another copy with the same history never does, as it would be published under the first one's link. Neither does a file that was moved since, unless `verso daemon relocate` recorded that. Both are shared as a new document. If the server has the first one, `verso share` then says so, with its link and the `verso unshare` command that deletes it. With `--no-owner-key`, the command looks for an earlier document too, but if it can't find out, it warns and shares the document.
- If the server may have created the document although `verso share` failed, the error MUST say so. With an owner key, it also says that the same command finds the document, and that `verso unshare` shows its link. Without one, nothing can find or delete it, and the error says that.
- What counts as the same copy: it has the same path in the document index, and on macOS and Linux, the file system has the same inode numbers for its store and for the revision that was first shared, and the same change time for that revision. So a copy that was moved to the path of the first one isn't taken for it. A copy that was restored from a backup isn't either, and is shared as a new document. On Windows, the creation times of the two are compared instead, which some programs can set.
- A document that already has a `doc_id` never gets a key.

## `verso unshare <target> [--remote <name>] [--yes]`

Delete a shared document from its server. `<target>` is `<stem>.md` or the document's share URL. `--remote` names the remote to delete it from (default: `origin`), and MUST NOT be given with a URL.

This needs the document's owner key (protocol §3.6), which `verso share` saved. Without it, the command fails: having the link, or a copy, is not enough. Documents that were shared before the server or the CLI had owner keys don't have one, and can't get one. The command also fails, without sending the key, if the server doesn't have owner keys.

- **It asks first,** and says that copies that other people have pulled remain. It MUST also show the file name and date the document was shared with, from the key's entry: a folder from somebody else can name any document in its `config.toml`. With `--yes` (`-y`) it doesn't ask. If stdin or stderr is not a terminal, it MUST fail without `--yes`.
- **A file whose `config.toml` names another document** isn't enough to delete that one with `--yes`. If the file isn't the very copy that the document was shared from (see "What counts as the same copy" under `verso share`), the command MUST fail with `--yes`, and ask for the share URL instead. Without `--yes`, it warns before it asks. This also happens after the file was moved, unless `verso daemon relocate` recorded that, after it was restored from a backup, and on another computer.
- **A file without the remote:** if the file has no such remote, or one without a document, the command MUST NOT delete anything, also not with `--yes`, and fails. The reply to `verso share` may have been lost, or the remote removed. So it lists a `verso unshare <link>` command for each document that this very copy (see "What counts as the same copy" under `verso share`) was shared as, from the owner keys, also if there is only one: the user could mean another that left no key. A document that only another remote of the file names MUST be listed apart from these, as a folder from somebody else can name any document in its `config.toml`. It asks the server for a document whose reply was lost. If a key is of another copy with the same history, or of this one before it was moved, the command shows the link of that document too.
- **It says what was deleted,** with the file name and date from the key's entry, unless `--quiet` is given.
- **What stays:** the file, its history, comments and suggestions, on this computer and wherever the document was pulled.
- **What goes:** the document on the server, for everyone. Its link stops working. On this computer, the remotes that name the document are removed from its `config.toml`, so `verso share` can share it again, as a new document with a new link. The key stays, marked as used up (`deleted_at`).
- If the document had already been deleted, the command says so, and cleans up in the same way. So after a lost reply, run it again.

**Where the keys are.** In `~/.verso/owner-keys.jsonl`, which only the user can read (`0600`). They are never in the `.verso.<stem>/` directory, a bundle, a log, an error message or a URL. Each line is a JSON object for one document, with its `key`, the server's `url`, the `doc_id`, the revision that was first shared (`initial_head`), the file name it had then (`name`), the ID of the local copy in the document index (`local_id`), what identifies its files (`copy`) and `created_at`. Once the document is deleted, `deleted_at` is added. If the `doc_id` isn't saved when `verso unshare` starts to delete the document, it is saved as `deleting` first, so that the command can be run again after a lost reply. `verso share` still asks the server for that document, as the deletion can have failed. `doc_id` is `null` until the server's reply arrives. The name is only for people to recognize the document by: moving or renaming the file changes nothing once `doc_id` is known. If other users can read the file, implementations MUST take that permission away, or warn if they can't. The reference CLI does this on macOS and Linux. On Windows, it doesn't check: a file it writes gets the permissions of `~/.verso`, so keep that directory private.

**Moving keys to another computer.** Copy the file, or add its lines to the file that is there:

```
ssh other-computer 'umask 077 && mkdir -p ~/.verso && cd ~/.verso &&
  touch owner-keys.jsonl && chmod 600 owner-keys.jsonl &&
  cat >> owner-keys.jsonl' < ~/.verso/owner-keys.jsonl
```

This restricts the file before it writes to it, and leaves no other copy behind.

Whoever has the file can delete these documents, so treat it like a password. Include it in your backups: **nobody can recover a lost key**, not even whoever runs the server, which has only a hash of it.

**A server that moved.** A key is only sent to the server it was made for, and never follows a redirect. If a server you trust has a new address, change `url` in the document's line of `owner-keys.jsonl` to the new one, with an editor that keeps the file private. Then run `verso unshare` with the document's link at the new address. The remote in `config.toml` still has the old address: change `url` there too, or remove the remote.

**Unencrypted connections.** Before it asks for owner keys or sends one over `http://`, the command warns on stderr, also with `--quiet`, unless the server is on the same computer. So does `verso share`.

**Deleted documents.** When the server says that a document was deleted (`DOCUMENT_DELETED`), `verso push`, `verso pull` and `verso share` fail and say so, and the daemon and `verso serve --sync` stop syncing it and say why in the browser. `verso serve --sync` also stops when the remote is removed, as `verso unshare` does. It doesn't start again by itself: restart it after sharing the document again. The local copy and its history are kept. To share it again as a new document, remove the remote (`verso remote <stem>.md remove <name>`) and run `verso share`.

## `verso push <stem>.md [<remote>]`

Push local revisions to remote (default: `origin`). `<remote>` is a remote name or a document share URL (`…/d/<doc_id>[/<slug>]`, protocol §3.5). Query server head, send missing objects. Push has no `--assets` option: the push wire format carries no transfer scope, and a pushing client MUST include every asset blob its new revisions introduce, except blobs it knows the server holds (protocol §3.2, §5.2, §5.5).

**Remote mode** (`<remote>` is a name, or omitted): the output is the document's share URL on its own line. The reference CLI does not print a revision count.

**URL mode** (`<remote>` is a share URL): before pushing, implementations first record the URL as a remote of the document. They reuse the remote that already has this `doc_id` (updating its `url` if the server changed), else write `origin`, or `remote-<first 8 characters of doc_id>` if `origin` already points at a different document. The fallback name is not checked for collisions: if a remote of that name already exists for a different document, it is overwritten. Rename or remove such a remote beforehand. This writes the document's `config.toml` (spec §6.3) and then updates the local document index (in `~/.verso/state.db`, a CLI-local record of where each `doc_id` lives on this machine, outside the document format). The remote is written before the push and stays if the push fails; the index is updated only after a successful push. A `rev` in the URL (protocol §3.5) is ignored. The output is `Pushed to <remote> (head: <rev_id_short>)` followed by `URL: <share URL>`, or `Already up to date.` when the server already has the local head and there is nothing else to send.

In remote mode, a successful push likewise refreshes the index entry when the remote can be read. `--quiet` suppresses all of the output above.

**Errors:** Behind or diverged → `push rejected: server error: <the server's message>`, followed by the commands to pull, merge if needed, and push again (Protocol Section 3.2). The server returns no `head`, or another one than was sent → an error that names both revisions and gives the `verso pull` command to see what the server has, and the `verso push` command to send the revision again if the server lacks it.

## `verso pull <target> [<remote>] [--assets <all|recent:N|head>]`

Pull revisions from remote (default: `origin`). `<target>` is `<stem>.md` or a document share URL. With a URL, the local copy is located (or downloaded) and `<remote>` MUST NOT be given. A `rev` in the URL (protocol §3.5) doesn't change what is fetched or where HEAD moves. Fast-forward if possible. If a fast-forward would overwrite uncommitted changes in the working copy, the fetched objects are stored, HEAD and the working copy are left untouched, and `verso pull` exits with an error directing the user to commit first (protocol §2.2). If diverged, print merge instructions. `--assets` narrows asset blob transfer scope (default `all`; see spec §23.5) and maps to `assetsScope` in the pull query (protocol §3.2). If the server refuses the pull with `PULL_TOO_LARGE`, the assets in scope are fetched over several requests (protocol §5.2).

**Output** (reference CLI; it prints no revision count):
- Fast-forward: `Fast-forward: <old_short> -> <new_short>`. When the local store has no HEAD yet (a first-time download), the old side is the literal string `null`: `Fast-forward: null -> <new_short>`.
- Already current: `Already up to date.`, or `Already up to date (local is ahead).` when local HEAD is ahead of the remote
- Diverged: merge instructions on stderr
- A URL pull that downloads a new local copy first prints `Downloaded to <path>`, then one of the lines above.

A successful pull refreshes the document's local index entry whenever the remote can be read (always, for a URL pull). A pull by URL also records the remote. If the index already locates a local copy, the remote is chosen as in `verso push` URL mode. A first-time download instead initializes a new store and writes `origin` unconditionally; that store and remote remain if the pull then fails.

## `verso merge [<stem>.md] <rev_id> [--no-auto-resolve] [--allow-unrelated]`
## `verso merge [<stem>.md] --from <bundle-or-dir> [--no-auto-resolve] [--allow-unrelated]`

Combine a revision into HEAD: `<rev_id>`, or with `--from`, the HEAD of another copy of the document. `<stem>.md` is optional when the current directory holds exactly one verso document. Giving both `<rev_id>` and `--from`, or neither, is a usage error (exit 2). A positional argument is only ever the `.md` file or a revision ID: anything else, such as a directory, is a usage error too, whether or not it exists.

**`--from`** takes a `.verso` bundle, or a directory that holds the other copy. Both give the same result for the same document, except that a directory can also hold revisions outside HEAD's history, which are checked and imported too. In a directory with several documents, the one with the same stem is used; if there is none, fail. Everything the other copy has is imported before HEAD moves: revisions, asset blobs the local store lacks (spec §23.5), contributors, comments and suggestions. The other copy's `config.toml`, including its remotes, is not. In a directory, the store and the files and directories read from it MUST NOT be symlinks, which could bring in another document's data; `<bundle-or-dir>` itself may be one. The other copy is checked before anything is imported: objects and asset blobs that don't match their hash, a revision whose content isn't a UTF-8 content blob, whose parent isn't a revision, or whose content or parent is in neither copy, or an unreadable file fail the merge without changing anything. Asset blobs that the other copy doesn't have, such as those left out of a bundle by `verso pack --assets head`, are not an error; a later `verso pack` needs them unless its own `--assets` leaves them out.

What happens to HEAD depends on how the two revisions are related:

- **Already merged** (the other revision is HEAD or an ancestor of it): HEAD and the working copy stay as they are. Comments and suggestions are re-anchored to HEAD.
- **Behind** (HEAD is an ancestor of the other revision): fast-forward. HEAD, the working copy and asset files move to the other revision, and no merge revision is written.
- **Diverged**: write a merge revision, as described below.

If HEAD would move and the working copy has uncommitted changes, fail without changing anything. A working copy that is missing counts as unchanged.

For a merge revision, find LCA, perform 3-way merge with auto-resolution (spec §8.3) unless `--no-auto-resolve` is given. All merges produce clean output — overlapping edits that cannot be auto-resolved use Last-Writer-Wins (spec §8.3.5), and so does the whole document when both sides differ from the base and from each other and either side's changes exceed the edit distance cap (spec §8.2.1).

If the two revisions share no common ancestor, fail without changing anything unless `--allow-unrelated` is given (spec §9.3.1).

The CLI MUST support `--no-auto-resolve`, which disables auto-resolution for that merge as spec §8.3.6 describes. Without the flag, the document's `[merge] auto_resolve` setting applies.

Create merge revision using sentinel contributor `verso-merge` and message `auto-merge` (spec §12.1), update HEAD and working copy. If conflicts were auto-resolved, report the count (e.g., `Merged cleanly (2 conflicts auto-resolved, 1 overlapping edit(s) resolved last-writer-wins)`). If the edit distance cap applied, say that one side's whole document was kept instead of reporting an overlapping edit. If last-writer-wins discarded text, name the losing revision and the `verso show` command that prints it.

**Output:**
- Already merged: `No revision changes (comments may still have been updated).`
- Behind: `Fast-forward: <old> -> <new>`
- Diverged: `Merged <other> into <head>`, then `New revision: <rev_id>`

## `verso comment [<stem>.md] list [--all]`

List comments and replies. Default: only the active ones in active threads (see `verso status`), so a reply in a resolved thread is left out. `--all` includes everything. Re-anchor to current HEAD for display. `[STALE]` and `[ORPHANED]` mark comments whose anchored text changed or is gone (spec §14, §15.2).

## `verso suggest [<stem>.md] list [--all]`

List suggestions. Default: pending only.

## `verso suggest [<stem>.md] apply <suggestion_id> [--commit]`

Apply a suggestion to the working copy. Does NOT auto-commit unless `--commit` is given: otherwise the user MUST run `verso commit` separately (spec §16.2). Apart from the replaced text, the file SHOULD stay as it is, including its line endings and Unicode form. Records the current author as `accepted_by` (spec §16.1), so it fails without changing anything when no author can be resolved (Section 8). A stale or orphaned suggestion is refused (spec §16.2). A suggestion becomes stale when a commit or merge changes the text it replaces, makes that text part of a longer word or number, or changes the text on both sides of it (spec §14.7), or when so much around it in a table has changed that it may be in another cell (spec §14.8). If the anchored text occurs more than once in the HEAD revision, ignoring differences in whitespace and in the text around it, the anchor's position says which one to replace; the suggestion is then refused while the working copy has uncommitted changes, as they may have moved or removed it. If it occurs once, the suggestion is also refused unless it is clear that the match in the working copy is the text it was made for. Changes to other lines are normally fine, and so are changes to one side of the text, unless it is short and nothing else on its line was kept. Changing the text, copying it, or moving it past other text is not. If the working copy is exactly the HEAD revision with other suggestions applied to it, all of them, and this one, made before the first was applied, those are not uncommitted changes in this sense: the anchored text can then be located even if it occurs more than once, unless the text around it is the same too, or there is too much to compare. In a large document in which much was changed or moved, the suggestion is refused as well, because comparing the two takes too long. A line that is the same as before, between lines that are the same, counts as the same line, even if it was typed again.

It warns about the other comments and suggestions that this makes stale or orphaned (see **Anchor warnings** under `verso commit`), without `--commit` too, although they only change with the next commit. Without `--commit`, implementations MAY miss some in a large document with many comments and suggestions, where looking for all of them takes too long; the commit itself MUST still report them as described there. The applied suggestion, and those that it rules out (spec §16.2), are not among them.

## `verso comment [<stem>.md] add <body> [--line <n> | --anchor <token> | --quote <text> [--occurrence <n>]]`

Add a comment, anchored to the target given (see **Targets** below) or, without one, to the whole document. If the working copy has uncommitted changes, a comment with a target is refused (exit 1). `--reply-to <comment_id>` replies to a comment instead, and can't be combined with a target (spec §15.3). `--author` and `--timestamp` override who wrote it and when.

**Targets.** `comment add` and `suggest create` find the text to anchor to in the HEAD revision:

- `--line <n>` is all of line `<n>` (1-based), which must not be blank.
- `--anchor <token>` is the text of the block with this token, as `verso read --anchors` prints it, without the brackets.
- `--quote <text>` is the span that matches `<text>`, which may cover several lines or paragraphs. `<text>` is first canonicalized like document content, except for whitespace at its end. If it doesn't occur, a span matches that differs from it only in runs of whitespace, for example because its lines are wrapped differently or a paragraph ends in it. In either case it must match exactly once. `--occurrence <n>` picks the `<n>`th match (1-based) if there are several.

The anchor's `exact` MUST be the document's own text, not `<text>`. If the target isn't exactly one place, implementations MUST NOT write anything or guess which place was meant; in particular, they MUST NOT use re-anchoring (spec §14) to find it. The error (exit 1) then helps to correct the target:

- For a quote that doesn't match, it lists up to 5 of the blocks closest to it, if any come close, each with its token, line and text.
- For a quote that matches several places, it lists those places (the first 20).
- For a token whose block had identical copies added or removed, it lists the copies there are now. For any other token that names no block in HEAD, there is nothing to compare, except that `suggest create` lists the closest blocks if the token is for uncommitted text.

## `verso suggest [<stem>.md] create (--line <n> | --anchor <token> | --quote <text> [--occurrence <n>]) (<replacement> | --delete)`

Suggest replacing the target (see **Targets** above) with `<replacement>`, or deleting it. Exactly one of `--line`, `--anchor` and `--quote` is required (exit 2). Changes to the working copy are ignored, so a token for a block with uncommitted changes is an error. A target that includes an opening or closing line of a fenced code block is refused, as those lines render as nothing.

## `verso apply [<stem>.md] <edits.json> [-m <message>] [--base <rev>] [--dry-run] [--json]`

Apply a batch of edits to the document and commit the result as one revision, or change nothing. `<edits.json>` is a file, or `-` for stdin, with a JSON array of at most 100 edits (implementations MUST refuse more). Each edit is an object with these fields, and no others:

| Field | Value |
|-------|-------|
| `anchor` | The token of the block to replace, as for `--anchor` |
| `exact` | The text to replace, as for `--quote` |
| `occurrence` | With `exact`, which match is meant (1-based), as for `--occurrence` |
| `replacement` | Required. The new text, or an empty string to delete the text |

Exactly one of `anchor` and `exact` is required. They are found in the HEAD revision by the rules for **Targets** above, all of them before any edit is made, so no edit can match the text of another. Unlike a suggestion, an edit may include the opening or closing line of a fenced code block.

If any edit can't be applied, or replaces some of the same text as another one, implementations MUST NOT change the document, its history or its comments. The error (exit 1) lists every such edit by its index in the array, from 0, as `edits[<index>]`, with the reason and what the target rules list to correct it. Implementations MAY leave out the closest blocks for some edits if finding them for all takes too long. Edits that touch but don't overlap are applied.

A deletion that leaves nothing or only whitespace on its line removes the line too, also if it takes several deletions of the batch. Deletions with only whitespace between them on a line take that too, and a deletion at the end of a line takes the spaces and tabs before it. The text of a block doesn't include its list marker, checkbox, quote marker or code fences, so deleting it by `anchor` leaves those; `exact` can include them. The result is canonicalized, and comments and suggestions are re-anchored, as in `verso commit`. If the edits leave the text as it was, there is no new revision.

The command also fails, changing nothing (exit 1), if:

- the working copy, or an asset it refers to, has uncommitted changes, as the revision would include them;
- `--base <rev>` is given and HEAD is another revision;
- the document's comments can't be read;
- another program changes the file while the edits are applied. Its change is kept.

With `--dry-run`, the same checks are made, and the diff that would be committed is printed instead. The warnings about comments and suggestions (see **Anchor warnings** under `verso commit`) are given too.

**Output:** as for `verso commit`. With `--json`, an object, also with `--quiet`:

| Field | Value |
|-------|-------|
| `committed` | Whether there is a new revision |
| `rev_id` | The HEAD revision ID afterwards |
| `edits` | For each edit, in the order given, `start_line` and `end_line` (1-based and inclusive) of its replacement in the new text. For a deletion, both are the line that is now where the text was |
| `anchor_changes` | The comments and suggestions that this change makes stale or orphaned (spec §14), empty if there are none. The same with `--dry-run`. Each has `id`, `type` (`comment` or `suggestion`), `old_state` and `new_state` (`attached`, `stale` or `orphaned`), and `exact`, the text that it was on when it was last attached. One whose state stays as it was, or gets better, is left out |
| `diff` | With `--dry-run` only, the diff |

Errors are printed to stderr as text with `--json` too.

## `verso suggest [<stem>.md] reject <suggestion_id> [--reason <text>]`

Reject a pending suggestion. The document is not changed. Records the current author as `rejected_by` and, with `--reason`, the text as `rejection_reason` (spec §16.1). A blank reason counts as none. Fails when no author can be resolved (Section 8).

## `verso comment [<stem>.md] resolve <comment_id>`

Mark a comment thread as resolved.

## `verso remote [<stem>.md] add <name> <url> [--doc-id <doc_id>]`

Add a remote to the `[remotes]` section of `.verso.<stem>/config.toml`. Name must match `[a-zA-Z0-9_-]+`. Value is the server base URL (SHOULD be HTTPS; see spec §6.3).

Options: `--doc-id <id>` records the document ID on the server as the remote's `doc_id`, attaching the remote to a document that already exists there. Implementations MUST reject an ID that is not valid (protocol §3.1).

`<url>` MAY instead be a document URL of the form `<base>/d/<id>` or `<base>/d/<id>/<slug>` (the link `verso share` prints, protocol §3.5), where `<base>` is the server base URL and may itself have a path; the document part is at the end of the URL. When both readings fit (`<base>/d/d/<id>`), the slugless form, ending at the last `/d/<id>`, wins. A URL that fits neither form is a server base URL. Implementations MUST then record `<base>` as the remote's `url` and `<id>` as its `doc_id`; the slug is ignored. If `<id>` is not a valid ID (protocol §3.1), the command MUST fail without writing the remote, rather than take the URL as a server base URL. If `--doc-id` is also given and differs from `<id>`, the command MUST fail without writing the remote.

A remote added without a `doc_id` has no document to push to or pull from yet. `verso push` and `verso pull` on such a remote MUST fail with an error that names the remote. The push error SHOULD give the `verso share` command (with `--remote=<name>` for a remote other than `origin`; the `=` form keeps a name starting with `-` from being read as a flag) that creates the document. The pull error SHOULD first explain how to attach the remote to an existing document (re-add it with its document URL or `--doc-id`), and mention `verso share` only for a document that isn't on the server yet.

For all `verso remote` actions, `<stem>.md` comes before the action and MAY be omitted when the current directory contains exactly one verso document.

## `verso remote [<stem>.md] remove <name>`

Remove a remote. `<stem>.md` is optional, as for `verso remote add`.

## `verso remote [<stem>.md] list`

List remotes, one per line: the name, a tab, and the URL. If the remote has a `doc_id`, the URL is followed by ` (doc: <first 8 characters of doc_id>)`. `<stem>.md` is optional, as for `verso remote add`.

## `verso config [<stem>.md] list [--json]`

List the settings in effect, where each one comes from, and what it overrides. For `list` and `set author`, `<stem>.md` comes before the action and MAY be omitted as for `verso remote`. If `list` has no `<stem>.md` and the current directory contains no verso document, it lists the user's settings: the author that a document there would get, and the settings of Section 9. For a document, it lists its own settings (spec Appendix E) first, and then the user's.

**Output:** a line per value, in columns: the key, the value and the source. Values that are overridden follow the one in effect, without the key, from the one that would be used next, with ` (overridden)` after the source:

```
author.email     alice@work.example       .verso.plan/config.toml
                 alice@personal.example   ~/.verso/config.toml (overridden)
sync.auto_push   true                     default
```

- The keys are those in the two `config.toml` files, such as `merge.auto_resolve` or `servers.<name>`. A `<name>` with other characters than ASCII letters, digits, `-` and `_` is in double quotes, as in TOML: `remotes."a.b".url`. `default_server` can also come from `VERSO_SERVER`. A default is only listed if it is in effect. A setting without a value or a default is left out.
- `author.name` and `author.email` always have the same source, as Section 8 resolves them together. A source that lacks one of them isn't listed. For a rule of `[[author_rules]]` (Section 9), the source is `author_rules "<path>" in <global config.toml>`. The rule that applies to the document is listed also if another source overrides it, such as the saved author; without a document, it is the one for the current directory. A rule that can't be used gives a warning on stderr. If there is no author, a note on stderr says so.
- `remotes.<name>.auto_push` is what applies to that remote. If that is the value of `[sync]`, its source is `sync.auto_push in <path>`.
- `sync.excluded` comes from the document index if only that has it (see "Background sync" under `verso daemon`).
- Values are listed as they are written, also ones that are ignored where they are used, such as a relative path in `[daemon] pinned`.
- Not listed: rules of `[[author_rules]]` that don't apply, `spec_version`, `[defaults] message_required`, keys that verso doesn't know, and the agent name. A user name and password in a server's URL are left out, and what follows a `?` or `#` is shown as `…`.

With `--json`, the output is an object with `document` (the absolute path of the `.md` file, or `null`) and `settings`, a list of objects with `key`, `value`, `source` (`document`, `environment`, `author_rule`, `user_config`, `git`, `index` or `default`), `source_name` (the same for people to read) and `overrides`, a list of objects with `value`, `source` and `source_name`.

It MUST NOT change any setting or anything in the document's store, such as save an author there.

**Errors:** The document's config or the global config is invalid → exit 1. If that is because `[author]` lacks a name or an email, the error has the form of the command that sets both.

## `verso config [<stem>.md] set author "<name> <<email>>"`

Set `name` and `email` in `[author]` of the document's `config.toml`, the cached identity of Section 8, whatever it was. It takes both, in the format that `verso mcp --author` takes. Everything else in the file is kept, except a `contributor_id` in `[author]` (Section 8). This also works if `[author]` lacks a name or an email.

**Output:** `The next changes to <file> will be by <name> <<email>>`, and that past revisions keep their author. If the document has a contributor with this email and another name, also that theirs will show the new name.
**Errors:** No name or no email, an email without text on both sides of an `@` or with whitespace, or a control character in either (also one that changes the direction of text) → exit 1, and nothing is written.

## `verso config authors [<file>.md...] [--under <dir>] [--yes]`

Switch documents that already have a cached identity (Section 8) to the author that `[[author_rules]]` give them (Section 9). It lists the documents in the index whose saved author isn't that one, and then asks whether to switch them, which does the same as `verso config set author` for each. `--under` leaves out those that aren't in the folder `<dir>`, at any depth. Naming documents considers only those, also ones that aren't in the index; this can't be combined with `--under`.

- Left out are documents that no rule is for, and those without a saved author. Emails that differ only in case count as the same, as they give the same contributor ID. `VERSO_AUTHOR_*` have no influence.
- Without `--yes`, it MUST NOT change a document unless the user answers `y` or `yes`. If stdin, stdout or stderr isn't a terminal, it doesn't ask, and changes nothing. `--yes` switches the listed documents without asking.
- A document is skipped, with a warning that has the reason, if it is gone, if its path isn't valid Unicode, if its config can't be read, if its lock can't be had in time, if its saved author changed after it was listed, or if `verso config set author` wouldn't take the rule's author. The others are still switched.

**Output:** a line per document, sorted by path: the path, relative to the current directory if the document is in there, the saved email and the new one. If the names differ too, the line has both names and emails, as the document can be a copy of someone else's:

```
plan.md         alice@personal.example -> alice@work.example
q1/budget.md    Bob <bob@example.com> -> Alice <alice@work.example>
```

If a name changes, a note on stderr says that past revisions by the new email will show the new name. The question goes to stderr. Then `Switched <N> documents`. With `--quiet`, the list is left out if `--yes` is given.

**Errors:** A listed document couldn't be switched, or a named one was skipped → exit 1, after the others are switched. Other documents that are skipped don't change the exit code, as the index keeps documents that are gone. `<dir>` isn't a folder, or documents are named and there is no usable rule → exit 1. Both `--under` and names → exit 2.

## `verso pack [<stem>.md] [--output <path>] [--force] [--assets <all|recent:N|head>]`

Pack the document into a portable `<stem>.verso` bundle in the same directory, or into the file `<path>` with `--output` (see spec §22.5 and Section 14.1). Aborts if the working copy has uncommitted changes unless `--force` is given. `--assets` narrows which asset blobs are included (default `all`; see spec §23.6).

**Output:** `Packed <N> revisions into <path of the bundle>`

## `verso unpack <stem>.verso [--force]`

Restore a bundle to unpacked form: extracts `.verso.<stem>/` and checks out `<stem>.md` from the HEAD blob (see spec §22.6). Aborts if `.verso.<stem>/` already exists unless `--force` is given; `--force` replaces the store but preserves any existing working copy (Section 14.2). A remote in the bundle is its maker's choice, so unless this machine has used that remote before, the daemon doesn't sync with it until `verso daemon allow` (see "Consent to uploads" under `verso daemon`), and a note on stderr says so. If the replaced store had `auto_push = false` for the remote it synced with, and the bundle doesn't, the new store gets it too, with a note. If the user had excluded or included the replaced document (`verso daemon exclude`), that is kept too, whatever the bundle says, and if that can't be told, as its `config.toml` can't be read, the new one is excluded, with a note. Otherwise a bundle's `[sync] excluded = true` takes effect, with a note if it has a remote, and `false` is left out.

**Output:** `Unpacked <N> revisions into .verso.<stem>/`
**Errors:** Store already exists (without `--force`) → exit 1. Corrupt or invalid bundle → exit 1.

## `verso migrate <stem>.md`

Rewrite deprecated config keys to their current form — currently, a singular `assets_dir` string to a one-element `assets_dirs` list (spec §23.1). Idempotent; a no-op if no deprecated keys are present.

**Output:** `Migrated <stem>.md config` or `no changes`
**Errors:** Both `assets_dir` and `assets_dirs` present → `error: config has both assets_dir and assets_dirs; remove one and retry` (exit 1); implementations MUST NOT guess which one to keep. `verso migrate` MUST refuse to run (rather than guess) when both keys are present, and instead report the conflict for the user to resolve by hand (spec §23.1).

## `verso gc [--assets] [--keep-recent <N>]`

Prune asset blobs not referenced by any retained revision (spec §23.8). `--assets` selects asset blob collection (the only supported target). `--keep-recent <N>` retains blobs referenced by the N revisions nearest HEAD, selected as defined for `recent:<N>` in spec §23.5, instead of only HEAD. Always opt-in; blobs are never pruned automatically. See Section 15.4.

**Output:** Warns before deleting, then reports `Reclaimed <N> bytes across <M> blob(s)`.

## `verso validate <stem>.md [--strict] [--json]`

Check the document. Integrity checks cover the store: structure, config, objects (each revision's ID and each blob's hash), HEAD, asset blobs, and `comments.jsonl`. Every entry in the HEAD revision's asset list MUST have its blob in `asset-blobs/`; a missing one is an integrity error, whether or not the working copy still references the path. Only HEAD's list is checked, because older revisions can legitimately lack blobs after `verso gc --assets` or a pull with a narrower `--assets` scope. Content checks scan the working copy `<stem>.md`, committed or not:

- **V-01, asset missing and not in HEAD.** A referenced asset that is not on disk and not in the HEAD revision's asset list is a warning: `line 12: asset assets/chart.png is not on disk and not in the head revision`.
- **V-02, dead in-document heading links.** Every Markdown link whose destination is a fragment only (`[text](#some-heading)`, or a reference definition whose destination is `#some-heading`) should match the anchor ID of a heading in the same document; one that doesn't is a warning naming the line and the fragment, with the closest heading ID when one is a likely typo: `line 42: link #instalation matches no heading (did you mean #installation?)`. Heading IDs are the ones the reader assigns: [github-slugger](https://github.com/Flet/github-slugger) applied to each heading's text content (image alt text and line breaks contribute nothing), in document order, with `-1`, `-2`, … appended to repeats. Headings written as raw HTML blocks count: an explicit `id` attribute is used as-is and doesn't advance the repeat counter, and one without an `id` is slugged from its text. Character references in raw HTML headings decode as in HTML (the full HTML5 named-entity table), except that legacy references written without a semicolon (`&copy`) MAY be left undecoded. Raw HTML headings inside a paragraph, and raw HTML `<a href>` links, are not checked. Links with anything before the `#` (`other.md#x`, URLs), a bare `#`, and `#top` are not checked, nor are links inside code spans or code blocks. The fragment is percent-decoded before matching.
- **V-03, asset missing but recoverable.** A referenced asset that is not on disk, but is in the HEAD revision's asset list with its blob in `asset-blobs/`, is a warning naming the blob to copy back.

V-01 and V-03 look only at the asset paths a commit of the working copy would track (spec §23.3), each reported once, at the line of its first reference. References are found as in a commit, so there are none in code, HTML comments or front matter, and the message has the path after percent-decoding. An asset that is on disk is never reported, committed or not, and neither is one whose path is among verso's own files (spec §23.9). One that is in HEAD's list with its blob missing gets the integrity error above and neither warning. Implementations MUST NOT derive these warnings from a listing of `asset-blobs/`, which keeps superseded blobs, or of an assets directory, which several documents can share.

`--strict` exits 1 when there are warnings; without it, warnings are printed and only integrity errors set the exit code. `--json` replaces the human-readable report on stdout with a JSON array holding one object per finding: `rule` (`"V-01"`, `"V-02"`, `"V-03"`, or `"store"` / `"content"` for integrity and working-copy findings), `severity` (`"error"`, `"warning"` or `"info"`; `info` never affects the exit code), `line` (1-based, or `null`), `message`, and `suggestion` (for example `"#installation"`) when there is one. The two flags combine. A non-zero exit still writes a one-line reason to stderr under `--json`, so read findings from stdout and don't expect stderr to be empty.

**Output:** One `✓` or `✗` line per check, then warnings (`⚠`), notes (`ℹ`), and a count of errors and warnings.
**Errors:** Integrity errors → exit 1. Warnings with `--strict` → exit 1.

## `verso search <query> [--dir <path>] [--limit <n>] [--mode <hybrid|lexical|semantic>] [--fuzzy <0|1|2>] [--json] [--reindex]`

Search the working copies of documents, committed or not, and list the documents that match, best first. A document matches if its title, file name, headings, text or path has at least one of the query's words or phrases. Words are runs of letters and digits, compared ignoring case. Text in double quotes is a phrase, whose words must follow each other. Front matter isn't searched.

A query that is the ID or URL of a document finds that document (see **IDs and URLs** below).

By default the search covers the documents in the document index (Section 9) that are on disk and not archived. If there are none, or the index can't be read, a hint on stderr says so and nothing is found.

- `--dir <path>` searches the documents under `<path>` instead: every `.verso.<stem>/` store with its `<stem>.md`, in any subdirectory except hidden ones, `node_modules` and `target`. Symlinks to directories are followed, except to one that contains `<path>`, or that is left out itself or is inside such a directory under `<path>`. The documents are not added to the document index, and later searches without `--dir` don't return them.
- `--limit <n>` returns at most `<n>` documents (default 10, at least 1).
- `--fuzzy <n>` is the number of typos allowed in a word (default 1; 0 allows none). A typo is a letter added, left out or replaced, or two neighbors swapped. Only a word of at least four characters, outside quotes, that none of the searched documents contain is matched with typos. All other words are matched exactly.
- `--mode` selects the kind of search. `lexical` matches words. `semantic` needs an embedding provider, which isn't supported yet, so it is a usage error (exit 2). `hybrid` combines both, and without a provider is the same as `lexical`. The default is `hybrid` with a provider and `lexical` without.
- `--reindex` builds the search index again first. `<query>` may then be omitted.
- `--json` prints an array instead of text.

**IDs and URLs.** Before searching the text, the whole query, without white space around it, is compared with the `local_id`, `doc_id` and `remote_url` of the documents in the document index:

- **An ID:** documents whose `local_id` or `doc_id` is exactly the query, including case, come first. The usual text matches follow, without repeating those documents. If there are none, it is a normal search.
- **A local URL,** `http://<host>/d/<id>[/<slug>]` with a loopback host (`localhost`, `127.0.0.0/8` or `::1`): finds the document with that `local_id`, whatever the port, as the daemon's can change. A sync server can also run on a loopback address, so share links to the same server, including its port, are found too.
- **A share link,** `<server>/d/<doc_id>[/<slug>]`: finds the documents with that `doc_id` and server, as IDs are only unique per server. All working copies of the document are listed.

The slug and query string of a URL are ignored. With `#<heading_slug>`, the section with that anchor ID is the one shown. An ID that is the same but for Unicode normalization is used only if there is no exact one. The heading can also be one in raw HTML (`<h2 id="custom">`). Its section ends before the next heading of either kind, its excerpt starts with the heading's own text, and `heading` in `--json` has the Markdown headings leading to it. If there is no such heading, or no fragment, the result shows the start of the document.

A URL of this form is not searched as text, with one exception: other sites have such URLs below a path, such as `https://docs.google.com/document/d/<id>/edit`. So if no document is found, and the server's URL has a path and isn't that of any document in the document index, the URL is searched as text.

Otherwise, if no document is found, stdout is empty (`[]` with `--json`), the exit code is 0, and a note on stderr says that no document on this machine is known to have the URL, and for a share link, that `verso pull <url>` gets it. A document that isn't in the document index, such as one in a new clone, isn't known by its share link, even if it is under `--dir <path>`. If it is only outside of `--dir <path>`, the note says where it is. If the document index can't be read, a warning says that instead.

Any other URL is searched as text.

Archived documents are found by ID or URL, though not by text. `--dir` and `--limit` apply as usual.

`verso serve` can use IDs that aren't in the document index because it derives them from the document's path. If no stored ID matches an ID or local URL, it is compared with the derived ID of each document in the index, or of each one under `--dir`. The different ID that `verso serve` picks when two of them collide isn't found.

**Ranking.** A match in the title counts most, then the file name, headings, and text or path. When a word was matched with typos, documents that match more of the query's words come first, and among those with equally many, ones that match more of them exactly. A word that is in more than half of the searched documents, and in more of them than any misspelled word, only decides between documents that are otherwise equal in this. Sections of a document are ordered in the same way, where a word can also be this common among the sections of that document. So `the daemn` lists documents that contain "daemon" before those that only contain "the".

**Output.** For each document, its rank, title and path, then the headings leading to its best matching section, the line of the match, and an excerpt:

```
1. Local daemon (docs/local-daemon.md)
   Architecture > Lifecycle  (line 43)
   ...starts the shared background daemon if it isn't running...
```

If only the title, file name, path or a heading matched, the line is where the document or section starts, and the excerpt is the beginning of its text. Matches in the excerpt are highlighted if stdout is a terminal and color isn't disabled (Section 7). Control characters, including those that change the direction of text, are replaced, so a document can't send escape sequences to the terminal; `--json` escapes them instead, which keeps the values the same. If nothing matches, stdout is empty, stderr says so, and the exit code is 0.

**`--json` output:** an array, empty if nothing matches, with an object for each document:

| Field | Value |
|-------|-------|
| `path` | Absolute path of the `.md` file |
| `slug` | Its file name without `.md` |
| `title` | The first level-1 heading, or else the slug |
| `local_id` | The document's ID on this machine, as in the daemon's `/d/<local_id>` URLs, or `null` if it isn't in the document index. It means nothing on other machines: `doc_id` is the ID for sharing |
| `doc_id` | The document's ID on its server according to the document index, or `null` |
| `score` | A number for comparing results of the same search. The order of the array can differ from it when a word was matched with typos. `null` for a document found by its ID or URL |
| `match_kind` | `address` for a document found by its ID or URL, otherwise `lexical`. `semantic` and `hybrid` are reserved |
| `sections` | The best matching section, then at most two more. For an `address` match, only the section that the URL links to, or the start of the document |

Each section has `heading` (the headings leading to it, joined with ` > `, without the title; empty for text directly under the title), `heading_slug` (the heading's anchor ID, or `null`), `line_start` and `line_end` (1-based and inclusive, in the file), and `snippet` (the excerpt, on one line).

**The search index.** Each search first updates the index in the state directory's `search/` for files that changed or are gone. It is only a cache: it can be deleted at any time, and a damaged one is built again. On Unix, implementations MUST make the directory accessible only to the user, as it holds the text of the documents. If it is up to date, other searches at the same time make no difference. Otherwise, if another process is updating it and isn't done within a moment, the search uses its last complete state, with a note on stderr, and `--reindex` without a query fails. If that state has none of the searched documents, or there is none yet, the search waits for the other process instead, with a note on stderr if that takes more than a second, but fails if that takes too long (30 seconds).

**Errors:** The search index can't be read or written (the message names the directory to delete), another process takes too long to update it, or `<path>` isn't a directory that can be read → exit 1. If a document was found by its ID, a problem with the search index is only a warning, unless `--reindex` is given: the document is listed, without text matches. Invalid option value, or `--mode semantic` → exit 2. A subdirectory or document that can't be read, or a document that isn't a regular file, such as a named pipe, is a warning, and results for the document, or the documents in the subdirectory that were indexed before, are from when they last could be read.

## `verso search --status [--dir <path>]`

Print the number of documents and sections in the search index, its size on disk, the embedding provider (`none`), and the number of stale documents: those that changed or were deleted since they were indexed, and those that the search would cover but aren't indexed yet. A document that can't be read now counts only if it isn't indexed, or wasn't when the index was last built again. Changes nothing. Can't be combined with a query, `--reindex` or `--json` (exit 2).

## `verso open [<path>] [--no-open]`

Show a document in the browser. All documents share one background server, the local daemon, whatever directories they are in: `verso open` starts it on `127.0.0.1:3773` if it isn't running, registers the document with it, records the document in the document index (Section 9), and opens `/d/<local_id>`. `<path>` is a `.md` file, or a directory, which registers every document directly in it and opens the document list when there are several. Without `<path>`, opens `/`.

The browser is sent through a single-use sign-in link, `/auth?nonce=<nonce>&next=/d/<local_id>`, that expires after five minutes (see `verso daemon`).

`--no-open` prints that link instead of opening a browser.

If the running daemon was started by an older version of `verso`, or by another build of the same executable (rebuilt or reinstalled in place), `verso open` restarts it, keeping its token, and its port unless `VERSO_DAEMON_PORT` is set. A daemon started by another build at a different path, or with `verso daemon run`, is used as it is, with a warning: two installed copies of `verso` MUST NOT keep replacing each other's daemon.

**Output:** The document's URL on stdout, or with `--no-open` the sign-in link. Notices about starting or restarting the daemon go to stderr, and so does the note about documents that wait for consent to uploads (see `verso daemon`): all of them if the daemon was just started, otherwise the opened ones.
**Errors:** Port held by `verso serve` → exit 1 with a hint to stop it or move it to another port. Port held by any other process → exit 1. No document at `<path>` → exit 1, without starting the daemon.

## `verso daemon <start|stop|status|restart|run|token|sync|exclude|include|relocate|allow|keep-local>`

Control the local daemon. There is at most one per state directory (Section 9), enforced by a lock on `daemon.lock` that the daemon holds for as long as it runs.

- **`start`**: start the daemon in the background and wait until it answers. Exit 1 if it is already running or the port is taken. Then settles which documents may be uploaded (see "Consent to uploads" below).
- **`stop`**: ask the daemon to shut down, then terminate its process if it doesn't. Succeeds when the daemon isn't running.
- **`status`**: print the PID, version and build, port, uptime, number of documents it keeps in sync as they change (the Active ones), registered documents, and the documents that wait for consent to uploads with their remotes, and warn when the daemon is a different build from the CLI. Exit 1 if it isn't running.
- **`restart`**: stop the daemon if it is running and start it with a new token, on the same port unless `VERSO_DAEMON_PORT` is set. This is the only command that replaces the token. Settles uploads as `start` does.
- **`run [--foreground] [--port <port>] [--allow-origin <origin>] [--no-auth]`**: run the daemon in the terminal until interrupted. `--foreground` is the default and may be given for clarity. A port other than 3773 requires `VERSO_HOME` to be set, so a second daemon can't share the default state directory. The daemon never scans for another port. `--no-auth`, for development, serves documents without credentials (the `/daemon/...` routes still need the token). `--allow-origin` is described under `verso serve`.
- **`token`**: print the daemon's Bearer token. Exit 1 if it isn't running.
- **`sync [<file>]`**: have the daemon sync the document with its remote now, starting the daemon if it isn't running, and registering the document. `<file>` may be omitted when the current directory holds one document. The daemon uses the document's `origin` remote, or, without one, the first remote by name. It follows the background sync rules (Protocol Section 2.2): uncommitted edits are never pushed or overwritten, and `HEAD` doesn't move while the file has any. Prints what changed (`Fast-forwarded to <rev>`, `Merged the remote's changes as <rev>`, `Pushed (remote head: <rev>)`, or `Already up to date.`), and after a merge, a line for the overlapping edits and the asset files it settled by last-writer-wins, if any. As `verso merge` does, it names the revision whose text was discarded, with the `verso show` command that prints it, and says when one side's whole document was kept (spec §8.2.1). If the sync fails after merging, the error names that revision. A background sync names it in the daemon's log. When the remote has revisions that weren't brought in because the file has uncommitted edits, prints a warning to stderr and exits 0; commit and sync again to merge. When the remote's changes need a manual `verso merge` (unrelated histories, or overlapping edits to the text or an asset file with `[merge] auto_resolve = false`), exits 1 and leaves `HEAD` and the file unchanged. With `auto_push = false`, or without consent to uploads (both below), nothing is pushed, and the output says so if there is something to push. A remote that can't be reached, or stops answering for two minutes, exits 1, and so does a document that is excluded, or whose remote this machine hasn't used and the user hasn't allowed.
- **`exclude [<file>]`** / **`include [<file>]`**: stop the daemon from syncing the document, or let it again. This sets `[sync] excluded` in the document's `config.toml` to `true` or `false`, so it lasts across restarts, and neither command needs or starts the daemon. `verso push`, `verso pull` and `verso serve --sync` work on an excluded document.
- **`relocate <old> <new>`**: record that a document which is no longer at `<old>` is now at `<new>`, the path of its `.md` file. It moves no files. The document keeps its local ID, so its page keeps its URL, and its flags in the index. Exit 1 if the index has no document at `<old>`, if that one is still on disk, if there is no verso document at `<new>` (the `.md` file MUST be a regular file), or if the index has `<new>` as another document. Doesn't need or start the daemon; a running one acts on it at once.
- **`allow [<file>...] [--all]`** / **`keep-local [<file>...] [--all]`**: let background sync upload the documents to their remotes, or don't, and don't ask again. `--all` stands for all documents that wait for a decision. Without either, the current directory's only document. Neither needs or starts the daemon; a running one acts on the answer at once. Exit 1 for a document without a remote that has a `doc_id`.

**Background sync.** While it runs, the daemon syncs documents that have a remote with a `doc_id`, as `verso daemon sync` does, without being asked. It uses the same remote, and follows the same rules (Protocol Section 2.2).

- **Active** documents sync as soon as either side changes. They are the most recently used ones (by `lastUsedAt`, below), 50 unless `[daemon] max_active_sync` says otherwise, and pinned ones, which don't count toward that number: those pinned on the daemon's home page (`setDocumentPinned`, below), and those in `[daemon] pinned` (Section 9). The daemon watches their `.verso.<stem>/` directories, and the `.md` file too while the document is open in a browser. It listens for the remote's changes on `/d/<doc_id>/api/ws`; while it can't, it asks with `documentSyncStates` (Protocol Section 3.2) every minute.
- **Cold** documents, all others, are checked with batched `documentSyncStates` queries when the daemon starts, when the machine wakes up, and every 12 to 15 minutes. Those that differ from the remote are synced, which may make them Active.
- **Excluded** documents never sync, and nothing is asked about them. The exclusion is `[sync] excluded` in the document's `config.toml` (spec Appendix E), so it moves with the document, and a copy made of an excluded document is excluded too; afterwards each has its own. It also goes along if the store is committed to git, or packed. If the config doesn't have the key, the `excluded` flag of the document's path in the index counts, which is all an older verso set. Documents that are no longer on disk are left alone until they are back.
- **Archived** documents never sync either, and nothing is asked about them. The user archives a document, and brings it back, on the daemon's home page (`setDocumentArchived`, below). `verso daemon sync` fails on one, and `verso daemon allow`, `verso daemon include`, `verso share` and `verso unpack` (of a bundle with a remote) say in a note on stderr that it is archived. This is kept in the index only, so it is about the document at that path. `verso push`, `verso pull` and `verso serve --sync` still work.
- A sync that fails is tried again after about a minute, and then at growing intervals of up to an hour, or as soon as either side changes. The checks above don't shorten that wait; `syncAll`, waking up and `verso daemon sync` do.
- Commands that write a document don't wait for the daemon: it learns of the change from the document index.

**Consent to uploads.** The daemon uploads nothing to a remote before the user agreed to it. The decision is about a document on a server (`url` and `doc_id`), is kept in `state.db` (Section 9), and holds for every copy of the document on the machine and across restarts. Once the server says that the document was deleted, it is neither uploaded nor asked about any more, whatever the user decided. A `verso push` or `verso pull` that succeeds, or `verso daemon allow`, ends that.

- `verso share` counts as agreeing, unless the user chose to keep the document local.
- Any other document with a remote is **held** until the user decides, also if it is up to date with the remote. The remote's changes are brought in, but nothing is uploaded: not a commit made here, nor a merge commit made to bring them in. Among them are all documents that had a remote before this machine had background sync, and those linked later with `verso remote add` or `verso pull`.
- A remote this machine hasn't used (with `share`, `push`, `pull` or `remote add`), such as one that came with a git checkout or a bundle, isn't contacted at all before the user allows it.
- `verso push` still works, but doesn't answer the question for later changes. Nor does being up to date.

If any documents are held, and stdin and stderr are a terminal and `--quiet` isn't given, `verso daemon start` lists them all with their remotes, and then asks once: `a` uploads all, `k` keeps all local, `s` asks about each (where `q` leaves the rest for later), and Enter decides later. Any other answer, or none, leaves them held. Otherwise it doesn't ask: the documents stay held, and it says so on stderr, also with `--quiet`, with the commands that decide. It lists up to 10 documents there, and only counts them if there are more. `verso daemon status` lists them all, `documents` in the GraphQL API has each document's `upload` state, and the daemon's log names each once when it has something to upload, or when its remote isn't contacted.

Excluded and archived documents, and ones with `auto_push = false` whose remote is known, are not asked about. `verso serve --sync` needs no consent: the option is given for one document each time.

To keep commits, comments and suggestions local until `verso push`, set `auto_push = false` in `.verso.<stem>/config.toml`, for the document (`[sync]`) or for one remote (spec Appendix E). The remote's changes are still brought in. This applies to `verso daemon sync` and `verso serve --sync` too.

The daemon listens on `127.0.0.1` only and applies the request checks described under `verso serve`. Every request except `GET /auth` and `GET /health` MUST carry credentials, or it gets `401`:

- `Authorization: Bearer <token>`, for scripts. The control routes (`/daemon/...`) accept nothing else.
- A session cookie, for browsers. `GET /auth?nonce=<nonce>&next=<path>` uses up a nonce, sets the `HttpOnly; SameSite=Strict` cookie `verso_session_<port>`, and goes to `next`, which MUST be a path on the same server: by a `302`, or, when the link was followed from another site, by a `Refresh` header, because browsers hold a `Strict` cookie back from such a redirect. For the same reason, a page opened from another site without the cookie gets a `401` whose script opens it again through `/auth?next=<path>`, which needs no nonce when the browser has a session. Cookies belong to one host name and `verso open` uses `127.0.0.1`, so the daemon redirects pages opened on `localhost` without the cookie there. A WebSocket opened with the cookie MUST also send an `Origin`. Sessions last until the browser drops the cookie or the token is replaced; the UI then asks the user to run `verso open`.

Browsers send a cookie to every port of a host. A server that the user visits on another port of `127.0.0.1` therefore receives the session cookie and could use it to read and change documents, and to pin, archive and forget them, and relocate a missing one to another copy of itself (`relocateDocument`, below), though not to control the daemon or learn its token. `verso daemon restart` ends all sessions.

The daemon has a GraphQL API at `/graphql`, with the same checks and credentials: queries and mutations by `POST` with a JSON body, and all operations, subscriptions included, over a WebSocket with the `graphql-transport-ws` subprotocol. It has two parts: the document API below, and what only the daemon has, listed after it.

The [document API](api/README.md) is a draft, and only its queries are there so far: `capabilities`, `document(id)`, `defaultDocument`, which is null in the daemon, and `workspaceDocuments`. `verso serve` has these too, at its own `/graphql`, by `POST` only and with the same checks as its other routes. The `remotes` capability is false for now, so `share` and `syncStatus` are null.

- **`documents`** lists the documents in the document index, most recently used first (by `lastUsedAt`, below), each with its state: `ACTIVE`, `COLD`, `EXCLUDED` or `ARCHIVED` (above; a document without a remote is `COLD` unless it is one of the last two, and one that is both is `ARCHIVED`), or `MISSING` (no longer on disk). `excluded` says whether it is excluded, for a `MISSING` one going by the index, and `pinned` and `archived` are its flags in the index. `pinnedByConfig` says whether `[daemon] pinned` (Section 9) has it, which keeps it pinned whatever `pinned` is. Excluded documents are left out unless `includeExcluded` is true, and archived ones unless `includeArchived` is; `includeCold: false` leaves out the Cold and Missing ones that are neither. `upload` says whether its changes are uploaded by themselves: `ALLOWED`, `HELD`, `UNKNOWN_REMOTE` (held, and the remote isn't contacted), `KEPT_LOCAL`, `OFF` (`auto_push = false`), or `DELETED` (from its server, so it isn't synced at all), and is null without a remote. At startup the daemon reads the Active documents first, and the Cold ones in the background. Until a document has been read, its `head`, `dirty`, comment count and suggestion count are null. `lastUsedAt` is the latest of the document's `last_seen` and `last_opened` in the index and its most recent activity: the newest `created_at` among its 50 latest revisions (walking back from `HEAD`), and the newest `created_at` or `last_modified` among its comments and suggestions, ignoring deleted comments. The later of the index's two, and the activity, are each ignored if later than now, so a wrong clock can't keep a document first. It is null if neither is known.
- **`recentActivity`** lists the latest revisions, comments and suggestions across documents, except archived ones; with `unresolvedOnly`, only unresolved comments and pending suggestions. For an agent's item, `author` names the agent and the person it acted for, such as `claude for Alice`. **`daemonStatus`** describes the process, and **`capabilities`** what the server offers. Besides those of the document API, the daemon has `localDocuments`, `backgroundSync`, and `documentControls` for the next four mutations.
- **`syncDocument(docId)`** syncs a document with its remote, as `verso daemon sync` does, and returns the outcome: its `state` (`SYNCED`, `REMOTE_AHEAD` or `CONFLICT`, with a `message` saying why for the last two), what happened to `head` (`headChange`: `UNCHANGED`, `FAST_FORWARD` or `MERGE`), whether it `pushed`, whether something is `unpushed` because of `auto_push = false` or `held` for lack of consent to uploads, how many overlapping edits and asset files a merge settled by last-writer-wins (`lwwCount`, `assetConflictCount`), the revisions that hold the discarded text (`discardedText`: for each merge that discarded any, `revId`, `lwwCount`, and `wholeDocument`, true when the other side's whole document was kept, spec §8.2.1), `assetRestoreError` if the current revision's asset files couldn't all be written (the next sync tries again), and how many of the remote's comments and suggestions were held back (`heldBackReviewCount`) until a sync can bring in its revisions. It fails if the remote can't be reached or may not be contacted, or the document is excluded. Each document's `syncState` in `documents` is the state its last completed sync left it in, `syncing` is whether one is running, `syncError` is why the last try to sync it or check its remote failed (null once one succeeds), and **`documentSync(docId)`** returns that sync's outcome; a sync that fails changes neither `syncState` nor `documentSync`, though it may have merged before failing. Both are null until a document is synced, and the daemon forgets them when it stops.
- **`syncAll`** starts syncing every Active document, checks the Cold ones, and returns `true` without waiting for them.
- **`setDocumentSyncExcluded(docId, excluded)`** does what `verso daemon exclude` and `include` do, and returns the document. It fails if the document's store is missing.
- **`setDocumentPinned(docId, pinned)`** keeps a document with a remote Active however long ago it was used, or stops that. **`setDocumentArchived(docId, archived)`** archives a document, which also leaves it out of the text matches of `verso search`, or brings it back. Both set a flag in the index, so they last across restarts, and return the document. Neither changes `[daemon] pinned`: a document pinned there stays so, and the home page shows it as pinned by config and doesn't offer to unpin it.
- **`relocateDocument(docId, path)`** records that the files of a `MISSING` document are now at `path`, as `verso daemon relocate` does. `path` MUST be absolute or start with `~/` (on Windows also `~\`). The document keeps its `id`, so links to it still work, and its flags. It fails, changing nothing, if the document isn't missing, if there is no verso document at `path`, or if the index has `path` as another document. (Forget that one first to replace it.) With only a browser session, not the token, it also fails unless the document at `path` has a remote with the `remote_url` and `doc_id` that the index has for the missing one, which a document that was never shared doesn't have. And the `.md` file and the store there MUST NOT be symlinks, and on Unix they and their directory MUST belong to the owner of the state directory, because anyone could put that `remote_url` and `doc_id` in a config. The error is then the same whatever is at `path`, so that it tells nothing about other files, and names the `verso daemon relocate` command to run instead. This holds with `--no-auth` too.
- **`forgetDocument(docId)`** removes a document from the index and returns `true`. Its page stops working. When a command records the document again, it gets a new `id`, and none of its former flags: an exclusion that only the index had, as older versions set it, is lost too.
- None of these four changes the `.md` file or its `.verso.<stem>/` directory.
- **`registerDocument(path)`** adds a document to the index, as `verso open` does. `path` MUST be absolute. Like the control routes, it accepts only the token, even with `--no-auth`.
- **`daemonEvents`** reports documents that are added, changed or removed, including counts as they are filled in. **`documentEvents(docId)`** reports changes to one document, including uncommitted edits to its file. It fails if the document's files can't be watched. Both send a `SUBSCRIBED` event first; a client that queries after it misses no changes. After an `EVENTS_MISSED` event, the client should query again.

`GET /health` returns `{"status":"ok","kind":"daemon"}`, or `{"status":"ok","kind":"serve"}` from `verso serve`.

## `verso serve [<path>] [--workspace <dir>] [--port <port>] [--strict-port] [--no-open] [--auth] [--allow-origin <origin>]`

Serve the document or directory at `<path>` (default: the current directory), or every document under `--workspace`, from the terminal until interrupted. It is independent of the daemon: it never writes the document index, and gives its documents local IDs of its own, which `verso open` doesn't use. When the port is taken it tries the next ten, unless `--strict-port` is given.

It listens on `127.0.0.1` only, and answers `403` to:

- a request whose `Host` is not `localhost:<port>` or `127.0.0.1:<port>`;
- a request, WebSockets included, with an `Origin` other than `http://` and the host the request was made to. A page on `localhost:<port>` can't make requests to `127.0.0.1:<port>`, because `localhost` may also be another program listening on `::1`. A request without `Origin` is accepted;
- a request other than `GET`, `HEAD` or `OPTIONS` with `Sec-Fetch-Site: cross-site`.

Its responses, like the daemon's, can't be shown in a frame.

**Revisions of a document.** A document's address on this server or the daemon answers with the document as JSON if `Accept` has `application/json`, else with the web page if it has `text/html`, and else as Markdown. `/index.md`, where `/` is a document, is always Markdown. The JSON and Markdown have the text of the file, with uncommitted changes. With `?rev=<rev_id>` (protocol §3.5), they have that revision instead:

- The text is the one that was committed, also if the revision is `HEAD`.
- The response header `X-Verso-Revision` has the full ID. The JSON has it as `rev_id`, along with the revision's `parents`, `contributor`, `message`, `created_at`, `content_hash` and `content`. It doesn't have the `head` and `author` of the answer without `rev`, which are not about the revision. `title` is from the revision's text; `local_id`, `path` and `filename` are the document's.
- The comment at the start of the Markdown, which is left out for `Accept: text/markdown` except at `/index.md`, names the revision, and not where to find comments and suggestions or how to add them, as those go with the latest text.
- If `rev` is invalid, ambiguous, empty or there more than once, the answer is `400`, and `404` if there is no such revision, with a JSON object that has the message as `error`.
- A redirect from a document's path to its address keeps `rev`.

The address of a file in an assets directory can name a revision in the same way (protocol §5.6). The answer is then the file that the revision recorded under that path, from `asset-blobs/` and not from disk, whatever `assets_dirs` says now, also with `X-Verso-Revision`. It is `404` if the revision has no such file, or its blob is missing or damaged; other errors are as above. An address by path (`/d/<path>`) names no document, so every error there is `404`. Without `rev`, the answer is the file on disk. For a file that `HEAD` records outside the `assets_dirs`, it is the contents that `HEAD` has, and `404` if the file isn't on disk. Verso's own files (Section 15.1) are never sent.

The JSON of a revision, `/api/revisions/<rev_id>` at a document's address, has `assets_by_rev` as `true` to say that the server does this. The web page asks for an old revision's own images only then. If the field isn't there, as with a server that would ignore `rev`, it shows the current images and says that they may be newer.

`--allow-origin <origin>` (repeatable) also accepts requests from that origin, and sends it CORS headers. They don't allow credentials, so where a token is required, pages of that origin can read responses only by sending the token, not with the session cookie.

No credentials are needed by default. With `--auth`, requests need them as on the daemon; the token is new on each run, and is printed at startup along with a sign-in link that works once.

A suggestion made in the browser on uncommitted text is refused with `409` and the `code` `UNCOMMITTED_COPY`, and nothing is stored, if that text, with the text around it, occurs more than once in the file and more often than in `HEAD`: it may be a copy, and if that were removed, accepting the suggestion could replace the original. The user should commit first and then suggest again. The daemon does the same. `verso suggest create` and the `suggest` tool of `verso mcp` only make suggestions on the text of `HEAD`, so this doesn't concern them.

## `verso mcp [--author "<name> <<email>>"]`

Run an MCP (Model Context Protocol) server on stdin and stdout until stdin is closed, for programs to create, read, review and edit documents. It works on files directly, taking the store lock like other commands, and doesn't need the daemon. stdout MUST carry only protocol messages; notes and warnings go to stderr. The tools MUST keep working if the client doesn't read stderr; notes may then be dropped. There is no note about uncommitted changes, as `read` returns `modified`.

| Tool | Arguments | Result |
|------|-----------|--------|
| `guide` | `topic?` | The text of `verso guide <topic>`, or the list of topics |
| `create` | `path`, `text?` | `path` (absolute), `rev_id`, `created` (false if the file was there already), `modified` (true if another program changed the file meanwhile, so that it isn't as in the revision) and `author` of a new document, made as `verso new` does. With `text`, that is the text of a new file. Without, the existing file at `path` is tracked |
| `read` | `path`, `offset?`, `limit?`, `max_block_chars?`, `grep?` | As `verso read --json`, with `remaining_blocks` (how many blocks follow) and, if there are any, `next_offset` (the `offset` that continues) |
| `status` | `path` | `head`, `modified` (whether the text has uncommitted changes, as in `read`), `open_comments` (unresolved threads) and `pending_suggestions` |
| `comment` | `path`, `text`, and at most one of `anchor`, `exact` and `reply_to` | The new comment |
| `suggest` | `path`, `replacement`, and one of `anchor` and `exact` | The new suggestion. An empty `replacement` suggests a deletion |
| `list_annotations` | `path`, `include_closed?` | `head`, `threads`, each a comment with its `replies`, and `suggestions`. Without `include_closed`, only unresolved threads, active replies and pending suggestions. A reply whose thread is missing is a thread of its own, here and in `open_comments` |
| `edit` | `path`, `edits`, `message?`, `base?`, `dry_run?` | As `verso apply --json`: all `edits` are committed as one revision, or none are |
| `accept` | `path`, `id` | Applies a pending suggestion and commits it. `suggestion`, `committed` and `rev_id` as for `edit`, `not_applicable`, the IDs of the pending suggestions it ruled out (spec §16.2), and `anchor_changes` as for `edit`, without the accepted suggestion and those it ruled out |
| `reject` | `path`, `id`, `reason?` | The rejected suggestion, as `verso suggest reject` |
| `resolve` | `path`, `id` | The resolved comment, as `verso comment resolve`. `id` MUST be that of a thread's first comment: for a reply, the call fails with `invalid_input` and names the first comment |
| `log` | `path`, `limit?` | `revisions`, in the order of `verso log`, each with `rev_id`, `parents`, `author`, `created_at` and `message` if it has one, or, if it can't be read, `rev_id` and `error`. `remaining_revisions` is how many were left out |

- `create` MUST NOT replace a file or a store: it fails with `already_exists` if the document has a store, or, with `text`, if there is a file. Without `text`, it fails with `invalid_input` if there is no file. If it fails, also for lack of an author, it MUST leave no store, file or directory of its own behind. `path` MUST end in `.md`, can't be a URL, and MUST NOT start with a directory whose name starts with `~`, as `~` and `~user` aren't expanded.
- Of the tools for existing documents, only `edit` and `accept` change the `.md` file or create a revision. They MUST fail, changing nothing, if the working copy or an asset it refers to has uncommitted changes, or if another program changes the file meanwhile. `comment`, `suggest`, `reject` and `resolve` write only to the document's store and the document index, and the other tools write nothing.
- In the tool annotations, `readOnlyHint` is true for the tools that write nothing, and `destructiveHint` for `edit`, `accept`, `reject` and `resolve`, which do more than add something, so that clients can ask for approval.
- The server doesn't push. A running daemon that syncs the document pushes what the tools write, as for other commands, unless `auto_push = false`.
- `path` is absolute, or relative to the server's working directory. Except for `create`, it can also be a document share URL (`…/d/<doc_id>[/<slug>]`, protocol §3.5) of a document that the document index locates on this machine and that has a remote with that server and `doc_id`. Otherwise the call MUST fail. It MUST NOT download the document or make any other network request.
- A share URL can name a revision with `?rev=<rev_id>`, by its ID or at least the first 8 characters of it (protocol §3.5). The call MUST fail unless that is HEAD, and with `ambiguous` if it is the start of another revision's ID too. `read` still returns the working copy, as with a path: if that has uncommitted changes, `modified` is true and the text is not exactly that of the named revision. `edit` and `accept` MUST check that it is HEAD while they hold the store lock. No other form names a revision, but a value for `revision` in the query, or for `rev` or `revision` in the fragment (`#rev=<rev_id>`), MUST NOT be ignored: the call fails with `invalid_input`, and the message says to use `?rev=`. Other parts of the query and fragment are ignored, such as `#revision`, which is a link to a heading.
- `edits` is an array of 1 to 100 edits as in `verso apply`. `base` and `dry_run` are its `--base` and `--dry-run`. A blank `message` counts as none.
- `id` is an ID or a unique prefix of it of at least 8 characters.
- `log` returns at most 20 revisions unless `limit` (at least 1) says otherwise.
- `read` returns at most 50 blocks, of at most 2000 characters each, unless `limit` (at least 1) and `max_block_chars` say otherwise.
- `text` must not be blank.
- `anchor`, and `exact` with `occurrence?`, are the targets `--anchor`, and `--quote` with `--occurrence`, of `comment add` and `suggest create`, with the same rules.
- A comment has `id`, `status`, `author`, `text` and `created_at`, and a reply also `reply_to`. A suggestion has `replacement` instead of `text`, and `rejection_reason` if one was given. If they are on some text, `exact` is that text, `prefix` and `suffix` are the text around it, and `anchor_state` is `attached`, `stale` or `orphaned` (only while open or pending). If it is `stale` or `orphaned`, the others are those of its stored anchor, from before that (spec §14.9).
- In `list_annotations`, a thread or suggestion that is attached, with an anchor for `head`, also has `line`, the line it starts on in the text of `head` (1-based), and `token`, the token of the block it starts in (`null` outside of any block).

Results are given as structured content, and as the same JSON in a text block; `guide` returns only text. A failed call is a tool error (`isError`) with an object `error`, and the server keeps running. The object has a `code`, a `message`, sometimes a `hint`, and, where `comment add` or `suggest create` would list places in the document (see **Targets** above), `candidates`: those places, each with `token` (`null` outside of any block), `line` and `text`, which may be cut. Each match of an ambiguous `exact` also has the `occurrence` that picks it; its `token` is for the whole block. If `edit` can't apply some of the edits, the `code` is `edits_failed`, and `edits` lists those: each has its `index` in the array, from 0, and its own `code`, `message`, and maybe `hint` and `candidates`. The codes are:

| Code | Meaning |
|------|---------|
| `not_a_document` | The path isn't a verso document, or there is no copy of the share URL's document on this machine |
| `already_exists` | `create` would replace a document or a file |
| `dirty_working_copy` | The target can't be used, or nothing can be committed, because of uncommitted changes |
| `working_copy_changed`, `busy` | Another program was using the document. Trying again may work |
| `no_match` | No such text, block, comment or suggestion |
| `ambiguous` | The text, ID prefix or `rev` of the share URL matches more than once, or the number of identical blocks changed |
| `edits_failed` | Some edits can't be applied, so none were |
| `overlap` | Only within `edits`: the edit replaces some of the same text as another one |
| `head_moved` | HEAD isn't `base`, or the revision that the share URL names |
| `not_pending` | The suggestion was already accepted, rejected or ruled out |
| `not_active` | The comment is already resolved or deleted |
| `stale_anchor`, `orphaned_anchor` | The text that the suggestion replaces has changed, or can't be found any more |
| `no_author` | No author can be resolved (Section 8) |
| `invalid_input` | An argument is missing, unknown, malformed or out of range |
| `other` | Anything else, such as an I/O error |

If a call gives the warning about a cached identity (Section 8), its result also has it as `author_warning`, a string, besides it going to stderr. A failed call's result doesn't.

Comments, suggestions, revisions, and decisions on comments and suggestions are by the contributor that Section 8 resolves, with the agent of `--agent` or `VERSO_AGENT` (Section 8.1). `--author` names another person instead. That author is recorded as a contributor of the document, but MUST NOT be written to its `config.toml`. If `--author` or the agent name is malformed, the server doesn't start (exit 1).

## `verso licenses`

Print verso's own license, then the licenses and copyright notices of the other projects' code that the program contains. The text is part of the program, so this works offline and wherever `verso` was installed from. It is for the dependency versions in verso's `Cargo.lock`. A program built with others, which `cargo install` does without `--locked`, can contain code that the text doesn't cover.

# 5. Exit Codes

| Code | Meaning |
|------|---------|
| 0 | Success |
| 1 | General error |
| 2 | Usage error (bad arguments) |
| 4 | Network error |
| 5 | Authentication error |

# 6. Abbreviated Revision IDs

- Input: minimum 8 hex characters. Ambiguous → error listing matches.
- Output: 12 hex characters by default.
- The same rules apply to suggestion IDs. Comment IDs accept any unique prefix.

# 7. Environment Variables

| Variable | Description |
|----------|-------------|
| `VERSO_AUTHOR_NAME` | Override contributor display name |
| `VERSO_AUTHOR_EMAIL` | Override contributor email |
| `VERSO_AGENT` | Name of the agent running the command for that person (Section 8). `--agent` overrides it |
| `VERSO_SERVER` | Server for `verso share` when no flag or document remote gives one. A URL or a `[servers]` name (Section 9) |
| `VERSO_HOME` | User state directory (Section 9). Default `~/.verso/` |
| `VERSO_DAEMON_PORT` | Port `verso open` and `verso daemon` start the daemon on. Default 3773; any other value requires `VERSO_HOME`. A daemon that is already running is used on whatever port it has |
| `VERSO_NO_COLOR` | Disable colored output (also respects `NO_COLOR`) |

# 8. Contributor Identity Resolution

A contributor's name and email are resolved from the following sources, in precedence order:

1. Command-line options (if applicable)
2. Environment variables (`VERSO_AUTHOR_NAME`, `VERSO_AUTHOR_EMAIL`)
3. The rule of `[[author_rules]]` in the global config that applies to the document (`~/.verso/config.toml`, see Section 9)
4. `[author]` in the global config
5. Git config fallback (`user.name`, `user.email`), as it applies in the document's directory, whatever the working directory

Implementations MAY cache the resolved identity in an `[author]` section of the document's `.verso.<stem>/config.toml`. A cached identity takes precedence over sources 2–5, so later changes to the environment or global config do not affect a document that already has one. The cache is local CLI state, not part of the document format (spec Appendix E).

If a name and email cannot be resolved when a command requires a contributor identity (e.g., `verso commit`), the implementation MUST fail with an error instructing the user to configure their identity.

In each source, whitespace around the email is ignored. If nothing is left, that counts as no author, and the next source is used.

The resolved name and email populate the contributor record in `contributors.jsonl`. The contributor ID MUST be computed from the resolved email (spec §5.1.1). A `contributor_id` in `[author]`, which older versions saved, MUST be ignored, and is removed when `[author]` is next written. After the email in `[author]` is edited, new revisions, comments and suggestions therefore have another contributor ID. Earlier ones keep theirs, and the old email's record stays as it is.

**Warning about a cached identity.** A store can be a copy of someone else's, with their `[author]`. When a command or a tool of `verso mcp` records something as the cached identity, and sources 2–5 would give another email, ignoring case, it MUST warn, with both names and emails, the source of the other one, the full path of the document's `config.toml`, and the `verso config` command that changes the cached one, with the name and email to be filled in if `verso config set author` wouldn't take the other ones. The warning goes to stderr, also with `--quiet`, and is given once per command or call. A command MUST give it before it records anything. The write still succeeds. There is no warning if sources 2–5 give no author, if the emails are the same, or if a command-line option names the author. There is also none if the rule of `[[author_rules]]` for the document gives the email of the cached identity, even if the environment gives another: that is how a user confirms a deliberate difference. If sources 2–5 can't be read, for example because the global config or git's is invalid, the warning says that instead. `verso apply --dry-run` warns too.

`verso serve` and the daemon MUST attribute writes made over HTTP to the author that sources 2–5, or a cached identity, give for the document, whatever name and email the request has. They use those of the request, which the browser asks the user for, only if there is no such author. If the document's config or the global config that has to be read is invalid, the write fails. The environment is that of the server: for the daemon, of the command that started it. Neither serving a page nor a write over HTTP changes the document's `config.toml`.

The JSON of a document has the author as `author`, or `null` if none is configured or the config is invalid: `id` (the contributor ID), `name`, `email`, `source` (`document`, `environment`, `author_rule`, `user_config` or `git`), `source_name` (the same for people to read, such as the path of the file) and `document_config` (the path of the document's `config.toml`, relative to the document's directory). The web page shows the name, the email and where they come from, and says how to change them. If they are from git config, it also says once, before anything is written, that they will be used.

A write can say which configured author the page shows, in the header `X-Verso-Shown-Author`: its contributor ID, or `none`. If the document has a configured author by then with another ID, the server MUST record nothing and answer `409` with the `code` `AUTHOR_CHANGED` and that author as `author`. The page then shows that author, and the user can try again. Without the header, there is no such check.

## 8.1 Agents

An agent running a command for a person says so with the global option `--agent <name>` or the environment variable `VERSO_AGENT`. The option wins. If the value used is empty or only whitespace, there is no agent, so `--agent ""` overrides `VERSO_AGENT`. Implementations MUST NOT infer an agent from anything else, such as variables that agent tools set, and MUST NOT read one from a configuration file.

The name is trimmed and NFC-normalized. If the result breaks the rules of spec §5.1.2, a command that records a contributor MUST fail rather than record the person.

The agent is added to the name and email resolved above, whichever source they came from, including a cached `[author]` and `verso comment add --author`:

- The contributor ID is computed from the email and the agent name (spec §5.1.1). The record in `contributors.jsonl` has the `agent` field.
- It applies to everything the command attributes: revisions, comments, replies, suggestions and `resolved_by`. Merge revisions are still by `verso-merge`.
- The agent name and the agent's contributor ID MUST NOT be written to `config.toml`. The next command run without an agent is recorded as the person.

`verso serve` and the daemon MUST ignore `--agent` and `VERSO_AGENT` when attributing writes made over HTTP: an edit made in the browser is the person's, whoever started the server. An HTTP request names its own agent, and that agent is added to the person the server attributes the write to, by the rules above. A write with no email stays `anonymous`, with or without an agent.

# 9. Global Configuration

The global user configuration file lives at `config.toml` inside the user's verso state directory (`$VERSO_HOME` when set and non-empty; otherwise `~/.verso/`, where `~` is `$HOME` or `%USERPROFILE%` on Windows when `HOME` is unset). The same directory holds the document index, `state.db` (below), the owner keys of shared documents, `owner-keys.jsonl` (`verso unshare`), and the local daemon's files: `daemon.lock`, `daemon.json` (PID, port, version), `daemon.token` (readable only by the user), and `daemon.log`, and the `search/` directory of `verso search`. Per-store operations coordinate through an advisory lock file at `.verso.<stem>/lock`, which is local runtime state outside the document format and is not packed into `.verso` bundles.

**The document index.** `state.db` is a SQLite database whose `documents` table has a row for each document verso has used on this machine: its `path` (unique), `slug`, `local_id` (the ID in the daemon's `/d/<local_id>` URLs, which stays the same when the document changes), `doc_id` and `remote_url` if it is shared (as a command gave them, or from its config if they aren't those of one of its remotes), `last_seen`, `last_opened` (when the daemon's viewer last opened it), the flag `excluded` (as `verso daemon exclude` last set it; the document's own config comes first), and the flags `pinned` and `archived`, which the user sets on the daemon's home page. The `remotes` table has the consent to uploads (see `verso daemon`): a row per `url` (without a slash at the end) and `doc_id`, with whether the remote was set up or used on this machine (`is_set_up`), `may_upload`, which is null until the user decides, and whether the server said that the document was deleted (`is_deleted`). Commands that create a document, or change its text, history, comments, suggestions or remotes, record it there once they succeed, which is also how a running daemon learns of the change. Recording a document again keeps its `local_id` and flags, and its `doc_id` and `remote_url` unless the command has new ones. Rows of documents no longer on disk are kept until the user has them forgotten. If the index can't be written, those commands print a warning and still succeed. Commands that only read the index don't create the state directory.

- The path's directory is resolved but the file name is not, so a symlinked `.md` file, which has a store of its own, is a document of its own.
- The database uses write-ahead logging, so `state.db-wal` and `state.db-shm` can appear beside it. Where that isn't possible, as on some network file systems, it uses a rollback journal instead, with a warning when the database is created or converted. On Unix, implementations create `state.db` readable only by the user (`0600`), and the state directory too if they create it (`0700`).
- `PRAGMA user_version` holds the schema version, currently 2. Version 2 added `remotes`, with a row for each remote in `documents`, undecided. An implementation MUST NOT change a database whose version is newer than it supports, and reports an error instead.
- Earlier versions kept the index in `index.jsonl`. When `state.db` is first created, that file is imported, keeping each document's `local_id`, and then renamed to `index.jsonl.migrated` (or, if there already is one, `index.jsonl.migrated.1` and so on). It is not imported again.

`config.toml` holds settings shared by every document on the machine:

```toml
# Server `verso share` uses when nothing more specific is given (Section 10).
# A URL, or a name from [servers].
default_server = "https://vso.pub"

# Named servers, usable wherever a server is accepted (`--server local`).
[servers]
local = "http://localhost:3894"
staging = "https://staging.example"

# Default contributor identity (Section 8).
[author]
name = "Alice Author"
email = "alice@example.com"

# Another identity for the documents in a folder (Section 8).
[[author_rules]]
path = "~/work/"
email = "alice@work.example"

# What the local daemon keeps in sync (`verso daemon`).
[daemon]
max_active_sync = 50
pinned = ["~/notes/plan.md"]
```

| Key | Type | Description |
|-----|------|-------------|
| `default_server` | string | Server for `verso share` when no flag, document remote, or `VERSO_SERVER` gives one. A URL or a `[servers]` name. Replaces the built-in default. |
| `[servers]` `<name>` | string | A server base URL (`https://`, or `http://` for a server such as a local development one; see below). |
| `[author]` `name`, `email` | string | Contributor identity, used when both are non-empty. |
| `[[author_rules]]` `path`, `email`, `name` | strings | Contributor identity for the documents that `path` is for (see below). `name` defaults to that of `[author]`. |
| `[defaults]` `home` | string | Directory where documents fetched by URL are stored (default `~/verso`). |
| `[daemon]` `max_active_sync` | integer | How many of the most recently used documents with a remote are Active (default 50). |
| `[daemon]` `pinned` | list of strings | Documents that are always Active if they have a remote. Each is the path of an `.md` file, absolute or starting with `~/`; others are ignored with a warning. A running daemon follows changes to the file; if it is a symlink, a change to its target can take longer to be noticed. |

**Author rules.** The `path` of a rule in `[[author_rules]]` is a folder, for all documents in it at any depth, or the `.md` file of a single document. It is absolute or starts with `~/`.

- Paths are compared by whole components, so `~/work` isn't for `~/workshop`. Symlinks in the path of a folder, and in that of the folder of a document, are resolved first. The document's file name is not, as in the document index, so a symlinked `.md` file belongs to the folder that the link is in.
- If several rules are for a document, the longest path wins, whatever their order. Of rules for the same path, the last one wins.
- A rule without a usable `path`, without an `email`, or without a `name` if `[author]` has none either, MUST be skipped with a warning when the rules are consulted. Blank values count as missing. Such a rule MUST NOT make the rest of the file invalid, whatever the types of its values. A server MAY give each warning only once.

Server values (`--server`, the positional server argument of `verso share`, `VERSO_SERVER`, `default_server`) are resolved the same way:

1. A value containing `://` is a URL. It MUST start with `http://` or `https://`, and it MUST NOT contain a query string (`?`), a fragment (`#`), a backslash or a control character; implementations MUST reject any other URL with an error rather than repair it. The last two also apply to share URLs, and to the URL of a remote that a command sends to: `https://a\@b` looks like the server `b`, but requests to it go to `a`. For the positional argument only, implementations MAY use just the scheme, host and port of an otherwise valid URL, so a document URL such as `https://example.com/d/DOC_ID/slug` names its server.
2. Otherwise it is a name, and implementations MUST look it up in `[servers]`.
3. A name not in `[servers]` MUST be an error. Implementations MUST NOT fall back to another source, so a mistyped name never publishes to a different server.

Every server value above, including a `[servers]` entry and `default_server`, counts as a URL the user gave explicitly for the transport rule in protocol §3.3, so implementations MAY accept `http://` there. The built-in default server MUST use HTTPS.

A missing file is equivalent to an empty one. A file that exists but cannot be read or parsed MUST be an error for any command that consults it, rather than being treated as empty. `verso share` consults the file only when it needs a value from it: to resolve a name, or when no flag, document remote, or `VERSO_SERVER` gives a server. Unknown keys MUST be ignored. A running daemon reads `[daemon]` again when the file changes, and keeps the settings it has if the file can't be parsed.

Document remotes (`[remotes]` in `.verso.<stem>/config.toml`) stay per-document, because each one carries the `doc_id` for that document. A user config server is only an address; it has no `doc_id`.

The file itself is outside the document format: it is never stored in `.verso.<stem>/`, and no part of the format (revision hashing, merge, bundles) reads it. Values resolved from it still reach a document the same way as values from any other source. An identity from `[author]` or `[[author_rules]]` becomes the contributor of the revisions, comments and suggestions it creates, so its contributor ID is part of their ID preimages (spec §4.1.1 and §4.4), and it is registered in `contributors.jsonl` and may be cached in the document config (Section 8). A server resolved from it is recorded in the document's remote after `verso share`. The rules above apply to CLI implementations that read the file.

# 10. Configuration Precedence

For contributor identity (name and email):

1. Command-line options (if applicable)
2. Environment variables (`VERSO_AUTHOR_NAME`, `VERSO_AUTHOR_EMAIL`)
3. `[[author_rules]]` in the global config (`~/.verso/config.toml`)
4. `[author]` in the global config
5. Git config fallback

An identity cached in the document config takes precedence over 2–5 (Section 8).

For the agent name: `--agent`, then `VERSO_AGENT` (Section 8.1). No configuration file sets it.

For the server used by `verso share`, the first source that gives a value wins:

1. Command-line options (`--server`, or the positional server argument)
2. The document's remote (`[remotes]` entry named by `--remote`, default `origin`, in `.verso.<stem>/config.toml`)
3. Environment variable `VERSO_SERVER`
4. Global config `default_server` (`~/.verso/config.toml`)
5. The implementation's built-in default

Empty `VERSO_SERVER` and `default_server` values are skipped. Values from sources 1, 3 and 4 may be `[servers]` names and are resolved as described in Section 9; an unknown name is an error, not a reason to move to the next source. The document remote outranks `VERSO_SERVER` because its URL and `doc_id` belong together.

For other settings:

1. Command-line options
2. Document config (`.verso.<stem>/config.toml`)

# 11. Output Conventions

- Errors to stderr, prefixed with `error: `
- Warnings to stderr, prefixed with `warning: `
- Normal output to stdout
- An agent's contributor is shown with the person it acts for: `claude for Alice <alice@example.com>`
- `--quiet` suppresses stdout except for output-primary commands (`read`, `show`, `diff`, `log`, `apply --dry-run`, etc.)
- `--verbose` adds `debug: ` prefixed diagnostics to stderr

---

# 12. Packed-Mode Operation

The CLI MAY operate directly on a `.verso` bundle without unpacking to disk. When a `.verso` file is given as the target of any command, implementations SHOULD transparently unpack to a temporary directory, execute the operation, and repack atomically. The user need not manage the unpacked form.

This enables workflows where the bundle is the primary working artifact — for example, LLM-assisted editing or programmatic document manipulation via CLI.

---

# 13. Workflow Summary

Typical author workflow:

```
edit locally
  ↓
verso commit <stem>.md -m "draft"
  ↓
verso share <stem>.md
  ↓
reviewers comment on web
  ↓
verso pull <stem>.md
  ↓
revise locally
  ↓
verso commit <stem>.md -m "address feedback"
  ↓
verso push <stem>.md
```

No copy/paste between systems required. Comments and suggestions travel with the document.

# 14. Bundle Commands

## 14.1 `verso pack`

`verso pack <stem>.md` creates `<stem>.verso` as spec §22.5 describes. Before spec §22.5 step 1:

1. Compare the working copy against the HEAD content blob. If they differ, warn: _"uncommitted changes — commit first or use --force"_ and abort unless `--force` is given.
2. Determine the asset transfer scope from `--assets <mode>` (default `all`). The modes are the transfer scopes of spec §23.5, applied to the local blob cache rather than to a receiver: `all` (default) includes every locally cached blob, `recent:<N>` includes blobs referenced by the N revisions nearest HEAD (with the same lexicographic-`rev_id` tiebreak defined in spec §23.5), and `head` includes only blobs referenced by the head revision (spec §23.6).

With `--output <path>`, the bundle is written to `<path>` instead, with any extension. As with the default path, an existing file there is replaced atomically, but `verso pack` MUST refuse a `<path>` that is the document's own working copy or is inside its store.

If the document's `config.toml` isn't valid TOML, `verso pack` MUST fail, as it can't leave out `[author]` (spec §22.5 step 4).

`verso pack` is non-destructive: it does not remove the store or working copy.

## 14.2 `verso unpack`

`verso unpack <stem>.verso` restores the document as spec §22.6 describes. If `.verso.<stem>/` already exists, `verso unpack` MUST abort unless `--force` is given, in which case the existing store is replaced entirely, except for the user's own settings below. If `<stem>.md` already exists and differs from the HEAD blob, `verso unpack` warns but does not overwrite it. This applies even under `--force`; `--force` replaces the store only, not the working copy. If a file that unpacking writes would be the bundle itself, as for a bundle named `<stem>.md`, `verso unpack` MUST abort before writing anything.

The sender's cached identity (Section 8) is never used: `verso pack` leaves `[author]` out of the bundle, and `verso unpack` ignores one in a bundle from an older version. A bundle whose `config.toml` isn't valid TOML is refused. With `--force`, the new store keeps the whole `[author]` of the replaced one. If that had none, or its `config.toml` can't be read (spec §22.6 step 4 says when that is), the new store has none. If an `[author]` may have been lost that way, `verso unpack` says so, even with `--quiet`. The new store also keeps `[sync] excluded`, and an `auto_push = false` for the remote it syncs with.

The bundle's `assets_dirs` isn't used either (spec §22.6 step 4): the new store has the default, or with `--force` those of the replaced one. If the bundle has other directories, `verso unpack` names them, unless `--quiet` is given. Their files are restored as recorded, but new or changed ones are only recorded once the user adds the directory to `assets_dirs`.

Unless `--quiet` is given, `verso unpack` prints the identity that the next commit will use, where it comes from, and how to change it for this document. That includes the agent given for `verso unpack` itself (Section 8.1), as if it is given for the commit too. If no identity can be resolved, it says so, but still succeeds.

## 14.3 Merging a Bundle

`verso merge [<stem>.md] --from <path>.verso` merges a bundle into an existing document (Section 4), for example one that a collaborator sends back. The bundle is validated as in spec §22.6 step 1 and read into a temporary directory; nothing is unpacked next to it.

# 15. Asset Handling

Asset handling in the document format (the asset list, scanning, and transfer scopes) is defined in spec §23. This section covers what the CLI does with it.

## 15.1 Commit and Status Reporting

**Images.** `verso commit`, and `verso new` on an existing file, record the images and other media that the document shows from its assets directories, as defined in spec §23.3: Markdown images in every form, and `<img>`, `<video>`, `<audio>` and `<source>` with a `src`. Images in code, HTML comments and front matter, and escaped ones (`\![a](assets/a.png)`), aren't shown and aren't recorded.

Percent-encoding in an address is decoded once, as a browser does: `![a](assets/my%20chart.png)` is the file `my chart.png`. If the name of a file itself has a `%20` in it, write `%2520`. Otherwise the image isn't recorded, and the command warns that the file with the space is missing.

These warnings don't fail the command:

```
warning: referenced asset not found on disk: assets/my chart.png
warning: skipping invalid asset path: assets/../chart.png
```

The second is for a path that spec §23.9 doesn't allow. Both show the path after percent-decoding, with `U+FFFD` in place of control characters.

**Files whose contents aren't recorded.** A file that HEAD records stays recorded when `assets_dirs` doesn't list its directory, but only with the contents that HEAD has (spec §23.3). HEAD can come from someone else's bundle or server, and could name any file of the user. If the file on disk differs, a commit keeps HEAD's entry, and the command warns:

```
warning: 'notes/plan.png' differs from the last revision, but is not in a tracked assets directory, so its new contents are not recorded
  if everyone with this document may have them, add "notes" to [document] assets_dirs
```

A hidden file, or one in a hidden folder, is treated in the same way even in an assets directory, unless `assets_dirs` names the hidden folder itself. If HEAD has no entry for it, it gets none. The warning doesn't suggest a directory to add:

```
warning: 'assets/.env' is hidden, or in a hidden folder, so its contents on disk are not recorded
```

A file that can't be read fails a commit only if its new contents would be recorded.

**Verso's own files.** Nothing in a folder whose name starts with `.verso`, or in the state directory (`VERSO_HOME`), is ever read as an asset, even if `assets_dirs` lists it (spec §23.9):

```
warning: asset not read, because it is one of verso's own files: .verso/config.toml
```

**Files that aren't written.** Revisions can come from someone else, so no command writes a file for an asset if it is hidden, is in a hidden folder, or doesn't end like an image, video or audio file; spec §23.9 has the exact rule and the list. That goes for `verso pull`, `verso merge`, `verso unpack`, `verso show --assets`, and the sync of the daemon and `verso serve`, and also for replacing a file. The other assets are still written, and the command succeeds. It warns, unless the file is there with the same contents (`verso show --assets` says `not extracted`, and always warns):

```
warning: asset file not restored, because it is hidden, or in a hidden folder: .config/a.png
warning: asset file not restored, because its name doesn't end like that of an image, video or audio file: assets/plan.pdf
```

A commit records new contents of such a file as of any other, and warns the author:

```
warning: 'assets/plan.pdf' is recorded, but verso won't write the file for others, because its name doesn't end like that of an image, video or audio file
```

Someone who has an older version of such a file keeps it when HEAD moves. Their next commit doesn't bring that version back: if the contents are those that an earlier revision has for that path, HEAD's entry stays, with a warning. If a revision is missing from the history, an older version can pass for a change, and `verso commit` and `verso status` say so once. To record the old contents on purpose, save the file under another name and change the reference. `verso validate` doesn't suggest copying such a file from its blob.

**Files that can't be written.** A file that the file system refuses, for example because its name is too long or a file has the place of its directory, gets a warning, and the others are still written. The daemon and `verso serve` try again only if the reason can go away, such as a full disk or a missing permission. `verso show --assets --out` doesn't write through a symbolic link that is in the place of a file.

**Symbolic links.** `<stem>.md` can be a link to an existing Markdown file that isn't hidden, which can be in a hidden folder (spec §6.5). With any other link, commands that read or write the text fail before they store anything, also `verso new`, `verso serve` and the MCP server. The daemon's sync holds back the remote's changes, as for a missing file. A store that is a link, or has one directly in it, is refused by every command (spec §6.2):

```
".verso.notes/comments.jsonl" is a symbolic link, so verso doesn't use this document: the link could lead to any file
  hint: put the file or directory itself there, or delete the link and get the document again
```

The messages have no full path, and don't say where a link to a document leads, because `verso serve` shows them to its clients. `verso search`, the daemon and a `verso serve` of several documents leave out a document whose store is refused, and go on with the others.

**Untracked image references.** An image that is not in scope (spec §23.3), such as one outside every assets directory, gets no asset entry. To surface this, both commands SHOULD also warn about each **image** (Markdown images and `<img>`, not links or other media) that spec §23.3 finds to refer to a file of the document, if its path is allowed by spec §23.9, is not in scope, has at least one directory component, and exists as a file on disk, e.g.:

```
warning: image 'images/screenshot.png' is not in a tracked assets directory
  add "images" to [document] assets_dirs to track it
```

The second line is left out if the path is hidden or in a hidden folder. This warning MUST NOT fail the command, consistent with the missing-asset warning in spec §23.3. It MUST NOT be produced for a path that also triggers the missing-asset warning (nonexistent files are that warning's concern, not this one) — the two are mutually exclusive per path. It applies only to images: a plain link (`[...](...)`) to a path outside `assets_dirs` is a deliberate cross-reference in a format built for doc-to-doc links (spec Appendix F.9) and MUST NOT produce this warning. A path with no directory component (an image referenced alongside the document itself, e.g. `![x](screenshot.png)`) MUST NOT produce this warning either — there is no directory to name in the suggested fix, so "not in a tracked assets directory" would misdescribe the situation.

**De-referenced assets.** `verso commit` MUST NOT report that a commit de-referenced an asset (spec §23.3); `verso status` reports it instead (Section 15.3).

## 15.2 Log and Diff

`verso log` SHOULD display asset changes inline with revision history when assets have changed, using `+` (added), `-` (removed), and `~` (modified — same path, different hash) indicators. `verso diff rev1 rev2` SHOULD report asset differences alongside text diffs using the same indicators.

## 15.3 Status

`verso status` MUST report asset state in the categories defined in spec §23.7 (**new**, **modified**, **de-referenced**, **missing**), each defined against the head revision's own asset list, never against a directory listing of `assets_dirs`. New or changed files whose contents a commit wouldn't record (Section 15.1) are listed after these as `not recorded`. They don't count as changes to commit, and don't hold back a sync, but the working copy isn't called `clean` either: `Working copy: nothing to commit, but asset files differ from HEAD (see below)`.

## 15.4 Garbage Collection

`verso gc` SHOULD support pruning old asset blobs to reclaim disk space (spec §23.8):

- `verso gc --assets` — remove all blobs not referenced by HEAD. This makes historical asset recovery impossible.
- `verso gc --assets --keep-recent <N>` — retain blobs referenced by the N revisions nearest HEAD, selected as defined for `recent:<N>` in spec §23.5 (breadth-first distance from HEAD, lexicographic `rev_id` tiebreak).

Implementations MUST warn the user before deleting blobs and report the space reclaimed. Garbage collection is always opt-in; blobs are never pruned automatically.

---

# Appendix A: Section Map

Sections in this document and where they were in the v1.0 specification before the split:

| Old (verso-spec.md) | New (this document) |
|---|---|
| §25.1 Invocation | Section 2 |
| §25.2 Global Options | Section 3 |
| §25.3 Commands | Section 4 |
| §6.4, file-extension rule for `verso new` | Section 4, `verso new` |
| §8.3.6, `--no-auto-resolve` requirement | Section 4, `verso merge` |
| §25.4 Exit Codes | Section 5 |
| §25.5 Abbreviated Revision IDs | Section 6 |
| §25.6 Environment Variables | Section 7 |
| §5.2 Contributor Identity Resolution | Section 8 |
| §5.3 Global Configuration | Section 9 |
| §25.7 Configuration Precedence | Section 10 |
| §25.8 Output Conventions | Section 11 |
| §22.7 Packed-Mode Operation | Section 12 |
| §26 Workflow Summary | Section 13 |
| §16.2, the rule that applying a suggestion needs a separate `verso commit` | Section 4, `verso suggest apply` |
| §22.5, `verso pack`: uncommitted-changes check, `--force`, `--assets` mode | Section 14.1 |
| §22.6, `verso unpack`: `--force` | Section 14.2 |
| §23.1, `verso migrate` refusing to run on both keys | Section 4, `verso migrate` |
| §23.3, untracked-image warning; `verso commit` not reporting de-references | Section 15.1 |
| §23.4, `verso log` / `verso diff` asset indicators | Section 15.2 |
| §23.6, `verso pack --assets` modes | Section 14.1 |
| §23.7, `verso status` MUST report the asset categories | Section 15.3 |
| §23.8, `verso gc` | Section 15.4 |
