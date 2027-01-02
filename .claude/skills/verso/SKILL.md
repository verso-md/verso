---
name: verso
description: >
  Write, review and version documents as Markdown files the user owns. Use this skill whenever
  the user asks for a document to keep or share, such as a memo, plan, spec, proposal, report,
  design doc or decision record, even if they don't mention verso, unless they name another tool
  or format. Also use it to comment on, suggest changes to, compare or merge Markdown documents,
  and for anything about the verso CLI, verso commands or `.verso.*/` directories. Not for
  answers that belong in the chat, or for a code repo's own files, such as a README, unless
  verso already tracks them.
---

# verso — Markdown-native document versioning

verso gives Markdown files a built-in revision history with deterministic merges. Think of it like git, but for a single document — no repo needed, just a `.verso.<stem>/` directory co-located with your `.md` file.

**Check `verso guide` first.** The installed binary carries workflow notes that match its own version: `verso guide` lists the topics (`remotes`, `anchors`, `review`, `merge`), and `verso guide <topic>` prints one. This file can lag behind the binary; when they disagree, trust `verso guide` and `verso <cmd> --help`. Errors that a topic explains end with a pointer such as `see: verso guide merge`.

## Start a document

When the user asks for a document, write the Markdown file, then have verso track it:

```bash
# 1. write memo.md, with its whole text
# 2. record it as the first revision, with your own name as the agent
verso new --agent claude memo.md
```

Tell the user where the file is. After later changes to it, run `verso commit --agent claude -m "What changed" memo.md`. If there is no `verso` command, keep the Markdown file and say that it isn't versioned.

A new document stays on this computer. Run `verso share` or `verso push` only if the user asks for it.

## If you are an agent, say so

Set `VERSO_AGENT` to your name, or pass `--agent <name>`, on **every** command that writes: `new`, `commit`, `comment add`, `comment resolve`, `suggest create`, `suggest apply --commit`, `apply`. verso doesn't detect agents, so without it your work is recorded as the person's own.

```bash
export VERSO_AGENT=claude                    # for the whole shell session
verso commit --agent claude -m "Fix typos"   # or per command, if exports don't persist
```

- Use the same name every time: a different name is a different contributor. Case doesn't matter.
- The person's name and email are still resolved as usual (see [Configuration](#configuration)), and output shows `claude for Alice <alice@example.com>`. Don't put the agent's name in `VERSO_AUTHOR_NAME` or `config.toml`.
- `--agent ""` records the person even when `VERSO_AGENT` is set. Use it only for work the person did themselves.
- `verso serve` and the daemon ignore both, so edits made in the browser stay the person's.

## Quick reference

| Command | What it does |
|---------|-------------|
| `verso new <file>` | Create a new versioned document, or start tracking an existing Markdown file, keeping its text (`file` is required; accepts a bare stem or a `.md` path) |
| `verso commit -m "message"` | Save a new revision of the document |
| `verso status` | Show current revision, its author, who the next commit will be by, and whether the working copy is modified |
| `verso log` | Show revision history (add `--oneline` for compact view, `--limit N` to cap) |
| `verso diff [file] [rev_a] [rev_b]` | Show differences (default: HEAD vs working copy) |
| `verso read [file]` | Print the current document (the working copy). `--grep TEXT`, `--offset N`, `--limit N` and `--max-block-chars N` print part of it; `--anchors` puts a token before each block; `--json` adds line numbers and block counts |
| `verso show [file] <rev_id>` | Display a revision's metadata and content (file is optional; when given, it comes before the revision). `--assets [--out DIR]` extracts that revision's recorded assets instead |
| `verso merge [file] <rev_id>` | Merge a revision into HEAD (always produces clean output): a no-op if HEAD already has it, a fast-forward if HEAD is behind |
| `verso merge [file] --from <bundle_or_dir>` | The same with another copy of the document, a `.verso` bundle or the directory that holds it. Also brings in its comments, suggestions, contributors and assets |
| `verso comment <file> add <body> --line N` | Add a comment anchored to a line |
| `verso comment <file> add <body> --anchor TOKEN` | Add a comment anchored to the block with this token, from `verso read --anchors` |
| `verso comment <file> add <body> --quote TEXT [--occurrence N]` | Add a comment anchored to the span matching `TEXT` in HEAD (may span paragraphs; only whitespace, such as line wrapping or a paragraph break, may differ). If `TEXT` isn't there, the error lists the closest blocks. If `TEXT` matches more than once, the error lists candidates; `--occurrence N` (1-based) picks one |
| `verso suggest <file> create (--quote TEXT [--occurrence N] \| --anchor TOKEN \| --line N) <replacement>` | Suggest a replacement for the quoted text, a block or a line, found as for comments. `--delete` instead of a replacement suggests deleting it |
| `verso apply [file] <edits.json> [-m msg] [--base REV] [--dry-run] [--json]` | Make up to 100 edits and commit them as one revision, or change nothing. `-` reads stdin. Each edit is `{"exact": TEXT, "replacement": NEW}` (with `"occurrence": N` if TEXT repeats) or `{"anchor": TOKEN, "replacement": NEW}`; an empty replacement deletes. Needs a clean working copy |
| `verso gc [file] --assets [--keep-recent N]` | Prune asset blobs no retained revision references (default: keep only HEAD's; `N` must be at least 1). Asks first; `--yes` skips the prompt |
| `verso pack [file] [--output PATH] [--assets all\|recent:N\|head]` | Bundle the document + full history into a portable `<stem>.verso` file (tar+zstd), or into `PATH` |
| `verso unpack <bundle.verso>` | Restore the store and check out the working copy from a bundle |
| `verso open [path]` | Open a document in the browser through the shared background daemon (port 3773), starting it if needed. `--no-open` prints a sign-in link that works once. Every request needs that browser session or `Authorization: Bearer $(verso daemon token)` |
| `verso daemon start\|stop\|status\|restart\|run\|token` | Control that daemon. It belongs to the user: agents should not stop or restart it, and should test with their own `VERSO_HOME` and `VERSO_DAEMON_PORT` |
| `verso serve [path]` | Start the local REST + WebSocket server with the embedded viewer/editor UI. Needs no token unless `--auth` is given. Requests from another origin or `Host` get 403; `--allow-origin` permits one |
| `verso share <file> [--server URL\|NAME]` | Publish the document to a server and print a share URL. Server order: `--server` or server argument > configured remote > `VERSO_SERVER` > `default_server` in `~/.verso/config.toml` > https://vso.pub. A name (no `://`) is looked up in `[servers]` in `~/.verso/config.toml`; unknown names are an error. Using either default asks first, and fails without `--yes` when not on a terminal. `--remote` takes a remote name, not a URL |
| `verso unshare <file\|url>` | Delete a shared document from its server, for everyone. The local file and history stay. Can't be undone, so only when the user asks for it; `--yes` skips the confirmation. Needs the owner key that `verso share` saved in `~/.verso/owner-keys.jsonl`: never print or copy that file's contents |
| `verso push <file> [remote]` | Push new local revisions to the remote (default remote: `origin`) |
| `verso pull <file> [remote]` | Pull and merge revisions others have pushed (`<file>` may instead be a share URL) |
| `verso remote [file] add\|list\|remove` | Manage remotes. `add <name> <url> [--doc-id ID]` |
| `verso migrate <file>` | Upgrade a legacy `.verso/` store to `.verso.<stem>/`, and rewrite the deprecated `assets_dir` config key to `assets_dirs` |
| `verso validate <file> [--strict] [--json]` | Check the store's integrity (structure, config, objects, HEAD, assets, comments) and warn about referenced assets missing from disk and dead `#fragment` links. `--strict` fails on warnings |
| `verso search <query> [--dir PATH] [--limit N] [--json]` | Search the documents used on this machine (or those under `--dir`), uncommitted edits included. The query is one argument; put phrases in double quotes inside it. A document's ID or URL (`.../d/<id>`, also with `#heading`) finds that document. `--json` gives paths, sections and line ranges |
| `verso recent` | List recently accessed documents |
| `verso guide [topic]` | Print version-matched workflow notes (`remotes`, `anchors`, `review`, `merge`); no topic lists them |

Most commands take the `.md` file as a **positional** argument; it is inferred only when the current directory contains exactly one verso document. They have no `--dir` flag (only `verso search` does) — when you are not in the document's directory, pass the file path explicitly (e.g. `verso commit -m "msg" path/to/doc.md`). When a command does take a file, argument order is **file first**: `verso show [file] <rev>`, `verso diff [file] [rev_a] [rev_b]`, `verso comment [file] add ...`. The exception is `verso serve`, whose optional `path` argument can point at a specific `.md` file to serve, or at a directory to discover and serve every verso document under it.

## Core workflow

### Starting a new document

```bash
# Bare stem — creates proposal.md
verso new proposal

# Explicit .md path — from scratch or from an existing Markdown file
verso new draft.md
```

This creates a `.verso.<stem>/` directory alongside the file with the initial revision. The Markdown file becomes the "working copy."

### Making revisions

Edit the Markdown file normally with any editor, then commit:

```bash
verso commit -m "Add introduction section"
```

verso canonicalizes the Markdown (normalizing whitespace, line endings, Unicode) before hashing, so trivial formatting differences don't create spurious revisions. If nothing meaningful changed, it prints "no changes."

### Reading a document

To read the current text, use `verso read`, not `verso show` (which needs a revision ID and prints a metadata header). For a long document, read only what you need:

```bash
verso read doc.md                                  # the file, as it is
verso read doc.md --json --limit 0                 # just the counts: total_blocks
verso read doc.md --offset 0 --limit 40 --anchors  # the first 40 blocks, with tokens
verso read doc.md --grep "retry" --json            # blocks that mention "retry", with line numbers
verso read doc.md --max-block-chars 80             # the start of every block
```

- A block is a heading, paragraph, list item, code block, table row, HTML block or front matter. `--offset` and `--limit` count blocks, or with `--grep` the blocks that match.
- `start_line` in the JSON is what `comment add --line` and `suggest create --line` take, as long as `modified` is false. If it is true, commit first.
- To see what surrounds a match, take its `index` from the JSON and read again with `--offset` a little before it and `--limit`.
- JSON `text` leaves out list markers, task checkboxes and code fences. The plain output shows them, but `--grep` doesn't search them, so `--grep mermaid` doesn't find ` ```mermaid ` blocks.
- A token (`[3f9a12cd]`) names a block by its text, so it survives edits elsewhere but not edits to that block. Tokens aren't part of the document: never write them into the `.md` file.
- To comment on a block or suggest a replacement for it, pass its token to `--anchor` without the brackets. For part of a block, use `--quote`. A replacement is for the block's `text` as in the JSON, so without the list marker or code fences. To delete a list item with its marker, use `--line`. Put `--` before a replacement that starts with a dash: `--line 14 -- "- New item"`.

### Checking status and history

```bash
verso status          # shows HEAD revision, author, modification state
verso log             # full history
verso log --oneline   # compact: abbreviated ID + message per line
verso diff            # what changed since last commit
```

### Sharing and publishing

A committed revision is **local only**. To let others see it, publish to a remote:

```bash
verso share doc.md --server https://vso.pub   # first time: registers the doc on the server, prints a share URL
verso commit -m "edit" doc.md
verso push doc.md           # send new local revisions to the remote
verso pull doc.md           # fetch and merge revisions others have pushed
```

Name the server explicitly (`--server <url|name>` or a server argument). A bare `verso share doc.md` with no remote and no `VERSO_SERVER` prompts before publishing to the default server (`default_server` in `~/.verso/config.toml`, else the public https://vso.pub), and fails in non-interactive use unless you pass `--yes`. `--remote` takes a remote name such as `origin`; passing a URL there is an error.

Key rule: on a shared document, readers with the share URL see **only pushed revisions**. `verso commit` does not publish. When the user wants a shared doc updated for its readers, `verso push` after committing, otherwise the revision stays invisible to other readers and to other sessions that pull it.

### Packing, unpacking, and serving locally

For offline transfer (email, USB drive, air-gapped systems) without a remote server, pack the full history into a single portable file:

```bash
verso pack doc.md            # writes doc.verso (tar+zstd) alongside doc.md
verso unpack doc.verso       # elsewhere: restores the store and checks out doc.md
```

A bundle doesn't include the sender's `[author]`, so the recipient's commits are their own. `unpack` prints who the next commit will be by; `unpack --force` keeps the `[author]` of the store it replaces. The same goes for `assets_dirs`: the bundle's isn't used, and `unpack` names the directories to add if you want to record images from them.

To browse or edit a document with the viewer/editor UI instead of the CLI, start the local server:

```bash
verso serve doc.md           # serves one document; opens a browser tab by default
verso serve --workspace .    # serves every verso document found under a directory
```

`verso serve` accepts `--port`, `--no-open` (skip auto-opening a browser), and `--strict-port` (fail instead of scanning for a free port).

When an agent starts `verso serve` in the background, pick its own `--port` (never 3773, the default other people use), pass `--strict-port`, record the PID (`verso serve doc.md --no-open --port 4801 --strict-port & echo $! > "$T/serve.pid"`, with `T=$(mktemp -d)`), and stop only that PID with `kill`. Never stop servers by name or pattern (`pkill -f "verso serve"`, `killall`): that kills every `verso serve` on the machine, including ones other people and agents are using. In the verso repo, see [Running servers as an agent](../../../CLAUDE.md#running-servers-as-an-agent).

### Merging

verso supports merging from a revision ID within the same document, or from another copy of it, a directory or a `.verso` bundle:

```bash
# Merge from another copy of the document
verso merge --from ../colleague-copy/
verso merge --from doc-from-ben.verso

# Merge a specific revision by ID (minimum 8 hex chars)
verso merge a1b2c3d4e5f6
```

`--from` also brings in the other copy's comments, suggestions, contributors and assets. If the document was only behind, merge fast-forwards; if it already has everything, the text stays as it is. Uncommitted changes stop a merge that would change the text.

Otherwise merges use 3-way diff3 with automatic conflict resolution for common cases (both sides inserted at the same point, whitespace-only changes, sub-line edits that don't overlap).

### Resolving conflicts

All merges produce clean output. Most overlapping edits are auto-resolved (keep-both, whitespace, sub-line, superset). The rare case where both sides edit the exact same words differently is resolved by last-writer-wins: the revision with the later timestamp wins, ties break by lex-smaller revision ID. If both sides changed, to different text, and either adds plus removes more than 2,000 lines, last-writer-wins applies to the whole document. The losing text is always recoverable via `verso show <parent_rev_id>`.

## Configuration

Author identity is resolved in this order:
1. `.verso.<stem>/config.toml` `[author]` section
2. Environment variables `VERSO_AUTHOR_NAME` and `VERSO_AUTHOR_EMAIL`
3. The `[[author_rules]]` entry in the user config `~/.verso/config.toml` with the longest `path` that the document is in
4. `[author]` in the user config
5. `git config user.name` / `git config user.email`

If the saved `[author]` has another email than sources 2–5 give, writes warn on stderr but still go through. The document may be a copy of someone else's: tell the user, and let them decide whether to change it, with `verso config <file> set author "Name <email>"`. Past revisions keep their author. If the difference is deliberate, a rule in `[[author_rules]]` for the document with the saved email stops the warning.

`verso config [file] list` shows every setting in effect, its source and what it overrides (`--json` for scripts). Outside a document it shows the user's settings.

`verso config authors [file...] [--under <dir>]` lists the documents used on this machine whose saved author differs from what `[[author_rules]]` give. Without a terminal it changes nothing. Show the user the list, and add `--yes` only if they want those documents switched.

An agent name from `--agent` or `VERSO_AGENT` is added to whichever identity that gives. It is never saved to a config file.

The user config `~/.verso/config.toml` is shared by every document. Besides `[author]` it can name servers, set the default for `verso share`, and give the documents in a folder another author:

```toml
default_server = "https://vso.pub"   # URL or a [servers] name

[servers]
local = "http://localhost:3894"

[[author_rules]]
path = "~/work/"               # or a single .md file
email = "alice@work.example"   # name defaults to the one in [author]
```

The per-document `.verso.<stem>/config.toml` sets asset directories and merge behavior:

```toml
spec_version = "1.0"

[document]
assets_dirs = ["assets"]   # list, relative to the .md file; default ["assets"]

[author]
name = "Your Name"
email = "you@example.com"

[merge]
auto_resolve = true   # set to false to disable automatic conflict resolution
```

Older stores may have the singular `assets_dir = "assets"`. It still works as a deprecated alias for a one-element list, and `verso migrate <file>` rewrites it. Setting both `assets_dir` and `assets_dirs` is an error.

## Assets

Images and other media referenced from the Markdown are versioned with the document:

- **Tracked at commit.** `verso commit` records the media that the document shows from one of the `assets_dirs`: Markdown images in every form (`![...](assets/x.png "title")`, `![...](<assets/x y.png>)`, `![...][label]`), and `<img>`, `<video>`, `<audio>`, `<source>` with a `src`. Images in code, HTML comments, front matter and escaped text don't count. Percent-encoding is decoded once: `assets/a%20b.png` is the file `a b.png`, and a file with `%20` in its name is written `%2520`. A plain link (`[...](assets/x.pdf)`) is not tracked. Images outside `assets_dirs` aren't tracked either, except those that HEAD already lists. These keep the contents HEAD has: if the file changed, commit warns and doesn't record it until its directory is in `assets_dirs`. Only add a directory whose files may go to everyone with the document. Hidden files, and files in hidden folders, aren't recorded unless `assets_dirs` names the hidden folder. Files in folders named `.verso…` and in verso's state directory are never read. Commit warns about one that exists on disk in some other directory (`![x](images/x.png)`), but not about an image next to the `.md` file (`![x](x.png)`).
- **Part of the revision.** Each revision carries an asset list of `path`, `hash`, and `size` entries, and that list is part of the revision ID. Changing an image's bytes and committing produces a new revision even if the text is unchanged.
- **Blobs are content-addressed** in `.verso.<stem>/asset-blobs/<sha256>`. The working-copy files stay in the assets directory, never inside `.verso.<stem>/`.
- **History.** `verso log` and `verso diff` list the assets each revision added, removed, or modified. `verso show [file] <rev> --assets [--out DIR]` writes a past revision's images out so you can see them as they were.
- **Written only for media.** `pull`, `merge`, `unpack`, `show --assets` and background sync write an asset's file only if nothing in its path starts with `.` and it ends in a usual image, video or audio extension. Others, such as `assets/plan.pdf`, are recorded and sent but not written, with a warning. If your copy of one is an older version, commit keeps HEAD's; to go back to the old contents, save them under another name and change the reference.
- **`verso status`** reports assets against HEAD's asset list: **new** (referenced, on disk, not yet tracked), **modified** (tracked, in one of the `assets_dirs`, file changed), **de-referenced** (tracked, no longer referenced in the Markdown), and **missing** (referenced, not on disk). Files that differ but that a commit wouldn't record are listed as `not recorded`. A missing file warns at commit but doesn't fail it; HEAD's entry carries forward.
- **Packing.** `verso pack --assets <all|recent:N|head>` picks which blobs go in the bundle (default `all`). `head` leaves history in place but makes older revisions' images unviewable. `pack` checks that every blob in scope is present and aborts otherwise.
- **Not yet: push/pull assets.** The spec defines `--assets` for `push` and `pull`, but the CLI doesn't have the flag, and push and pull don't transfer asset blobs for current stores. Revisions still carry their asset lists, so a pulled revision can reference images whose blobs you don't have, and packing after such a pull can fail under any mode. To hand someone a document with its images, `verso pack` it from the store where it was committed.
- **`verso gc --assets`** deletes blobs not referenced by HEAD, or with `--keep-recent N`, not referenced by the N revisions nearest HEAD. Older revisions lose their images, permanently. Blobs are never pruned automatically.

## Directory structure

Each document gets its own co-located, stem-named store — `<stem>.md` pairs with `.verso.<stem>/`:

```
my-doc/
  document.md            # the working copy (editable Markdown)
  .verso.document/
    HEAD                 # current revision ID
    config.toml          # document configuration
    comments.jsonl       # comments and suggestions (append-only)
    contributors.jsonl   # known contributor identities
    objects/             # content-addressed blobs and revision objects
    asset-blobs/         # content-addressed embedded assets (images, etc.)
```

Remotes (added via `verso remote add`) are stored in `config.toml`, not as a separate directory. Asset working copies live in the `assets_dirs` directories next to the `.md` file (see [Assets](#assets)).

A legacy single `.verso/` store from older documents can be upgraded with `verso migrate <file>`.

## Key concepts

- **Revisions are immutable** — each revision gets a deterministic SHA256 ID computed from its content, parents, contributor, message, and asset list. Same inputs always produce the same ID.
- **Merges are deterministic** — auto-merge revisions use a fixed contributor identity (`verso-merge <>`) and message (`auto-merge`) so any two implementations produce identical merge revisions.
- **Revision IDs can be abbreviated** — use at least 8 hex characters when referencing a revision.
- **The working copy is canonical** — verso normalizes Markdown on commit (BOM removal, line ending normalization, trailing whitespace handling, blank line collapsing, Unicode NFC). Your content is preserved, but formatting is made consistent.

## Verifying changes and common gotchas

- **Argument order is file-first.** When you pass a file, it comes before any revision: `verso show [file] <rev>`, `verso diff [file] [rev_a] [rev_b]` — not rev-first. Passing a file after the revision errors. The file is optional and inferred when the current directory holds exactly one verso document, so pass it explicitly otherwise.
- **Do not pipe verso through `2>/dev/null | grep -c`.** If the command errors (for example, wrong argument order), the suppressed error plus an empty grep reads back as a misleading `0` that looks like real data. Run the command bare first to confirm its output, then grep.
- **Verify after commit and push**, especially on a shared doc: `verso diff [file]` should be empty, and `verso show [file] <rev>` should contain your change. Treat `verso status` and `verso diff` as the authoritative "is anything pending" signal.
- **verso assumes a single writer per document.** If several agents or people edit one shared working copy at the same time, `status` can read "clean" while the file differs from a given revision, and concurrent edits can interleave. Prefer one writer at a time and append-only edits, and verify explicitly after pushing. For many concurrent authors, give each their own document rather than sharing one working copy.

## Helping the user

When the user asks about verso, guide them through the appropriate workflow. A few tips:

- If they haven't set up author info yet, verso will try to pull from git config automatically and save it to `config.toml`. If that fails, suggest `verso config <file> set author "Name <email>"`, or setting `VERSO_AUTHOR_NAME`/`VERSO_AUTHOR_EMAIL` env vars.
- If they're confused about revision IDs, explain that they're SHA256 hashes and can be abbreviated to 8+ characters. `verso log --oneline` shows the abbreviated form.
- For merges, explain that all merges produce clean output. Overlapping edits use last-writer-wins. The losing text can be recovered with `verso show` on the parent revision.
- When the verso document isn't in the current directory, pass its `.md` path explicitly as the positional argument — there is no `--dir` flag.
- verso is not git — it versions a single document, not a whole repository. Each `.verso.<stem>/` directory tracks one co-located document.

For questions about the spec or internals, read `references/spec-summary.md` in this skill directory.
