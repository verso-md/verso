# verso

A portable, Markdown-native document format with deterministic revision history, comments, suggestions, and optional hosted collaboration.

> **Status: early/experimental.** verso is pre-release and under active development. The on-disk and wire formats are **subject to change** before stabilizing. There is no release yet, so build from source. Local authoring, commits, merges, comments, and suggestions work today; expect rough edges and breaking changes.
>
> The format, CLI and local viewer are open source (MIT). The hosted server, `vso.pub`, is optional and closed source.
>
> **Sharing to `vso.pub` is public to anyone with the link.** It has no accounts: anyone with a document's link can read and edit it. Sharing uploads the document's full history, including earlier drafts, and every contributor's name and email address. There is no way to delete a shared document yet. Don't upload sensitive content.

## Quick example

After [installing verso](#install), set your name and email in `git config`, or in `VERSO_AUTHOR_NAME` and `VERSO_AUTHOR_EMAIL`. verso records them on every revision and comment, and sharing makes them visible to anyone with the link.

```sh
echo "# My Document" > draft.md
verso new draft.md                                   # start tracking draft.md
echo "First paragraph." >> draft.md && verso commit -m "First draft"
verso share draft.md --server https://vso.pub        # upload and print a review link
verso pull draft.md                                  # later: fetch comments and edits
```

Reviewers open the link in a browser, comment, and suggest edits. `verso pull` brings their comments and revisions back into your local copy. [Getting Started](#getting-started) covers installing verso and each step in more detail.

## Why verso?

Today, writing a document and getting feedback on it means choosing between two broken workflows:

**Markdown + Git** gives you local-first authoring, plaintext portability, and version history — but review happens in a completely separate system (GitHub PRs, email threads, shared docs). Comments live in a web UI, disconnected from the document. They don't travel with the file, they don't survive a platform migration, and they're lost if the service shuts down.

**Google Docs** gives you inline comments, suggestions, and real-time collaboration — but the document lives on someone else's server, along with its comments and revision history. Word files can stay on your machine, but they don't work well with Git or plain-text tools.

verso is built on the idea that **review metadata — comments, suggestions, revision history — belongs to the document, not to a platform.** A verso document is a Markdown file with a portable revision history (a graph, like Git's), where comments and suggestions are anchored to the text and stay with it through edits, syncs, and bundles.

What makes this possible:

- **Deterministic revision IDs.** Revisions are content-addressed (SHA256 of canonicalized content + parents + metadata). Two people who independently merge the same branches get the same result, byte for byte. No central server needed to establish truth.
- **Anchored review state.** Comments and suggestions use dual anchoring — character position plus surrounding text context — so they survive edits across revisions via fuzzy re-matching. They live in a folder beside your file, not in a SaaS database, and `verso pack` puts everything into one file to send.
- **Graceful degradation.** If every tool in the verso ecosystem disappeared tomorrow, you'd still have readable Markdown files. The history and comments beside them are plain text and JSON too.
- **LLM-native.** Because verso documents are plain Markdown files on disk with a CLI for revision control, AI coding agents can participate directly in the authoring workflow. An LLM agent like Claude Code can edit the `.md` file locally, run `verso commit` to snapshot a revision, and `verso push` to sync — no browser automation, no API wrappers, no proprietary format parsing. The document format is the interface, and it's one that LLMs already understand.

The target workflow: write locally in your editor (or let an AI agent write for you), commit revisions, share a link for web-based review, pull comments back, revise, push — with the full review conversation preserved in the document's history, not locked in a platform.

## Getting Started

### Install

> **Note:** verso is not on crates.io yet, so build it from source. Don't run `cargo install verso`: that crate is an unrelated project.

Prerequisites:

- Rust 1.89 or newer (`rustup update stable`)
- Node.js 24.15 or newer 24.x (22.22.2+ and 26+ also work) and npm, to build the web UI that's embedded in the `verso` binary
- Optionally, [`just`](https://github.com/casey/just)

The web UI must be built before the Rust crates, because `cargo build` embeds `ui/dist` into the binary. With `just`:

```sh
git clone https://github.com/verso-md/verso
cd verso
just ui-build
cargo build --release
```

`just build-all` does both steps, but builds in debug mode, so the binary is `target/debug/verso`.

Without `just`:

```sh
git clone https://github.com/verso-md/verso
cd verso
cd ui && npm ci && npm run build && cd ..
cargo build --release
```

Then optionally copy the binary to your PATH:

```sh
cp target/release/verso /usr/local/bin/
```

If you plan to contribute, run the one-time repo setup to enable local git hooks:

```sh
just setup
```

### Create a document

```sh
# Start with an existing Markdown file
echo "# My Document" > draft.md
verso new draft.md
```

This creates a `.verso.draft/` directory alongside your file (the suffix matches the document's filename stem), stores the initial revision, and sets `draft.md` as your working copy.

> When you create a document, verso saves your name and email in `.verso.<stem>/config.toml` under `[author]`. They come from `VERSO_AUTHOR_NAME`/`VERSO_AUTHOR_EMAIL`, then `~/.verso/config.toml` (which can have [another author for a folder](#another-author-for-some-folders)), then `git config`. To change them for that document later, run `verso config draft.md set author "Alice <alice@work.example>"`. `verso status` shows who the next commit will be by, and commands warn if the saved email isn't the one you would otherwise use, as in a copy of someone else's document. With another email you count as another contributor, and earlier revisions keep the old one. `verso pack` leaves them out, so whoever unpacks the bundle commits as themselves. Edits made in the browser are by the same author, and the page asks who you are only if none is configured.

### Edit and commit

Edit your Markdown file with any editor, then snapshot a revision:

```sh
verso commit -m "First draft"
```

verso canonicalizes the content (normalizes whitespace, line endings, Unicode NFC) and stores a new immutable revision. If nothing changed, it tells you.

When the current directory contains exactly one verso document, per-document commands (`commit`, `status`, `read`, `log`, `diff`, `show`, `merge`, `comment`, `suggest`, `gc`, `pack`, `remote`) infer the file automatically — pass the `.md` path explicitly when you have more than one document in the same directory. `share`, `push`, `pull`, `validate` and `migrate` always take the `.md` path.

### Read a document

```sh
verso read                    # the current text
verso read --grep "budget"    # only the blocks that mention it
verso read --json --limit 20  # the first 20 blocks, with line numbers
```

### View history

```sh
verso log               # full revision details
verso log --oneline     # compact view
verso diff              # changes since last commit
verso show <rev_id>     # display a specific revision
```

Revision IDs are SHA256 hex strings. You can abbreviate them to 8+ characters in any command.

### Merge

If two lines of editing diverge from a common ancestor, merge them by pointing at the other copy, either the directory that holds it or a `.verso` bundle:

```sh
cd my-copy
verso merge --from ../their-copy
verso merge --from their-copy.verso
```

This brings in the other copy's revisions, comments, suggestions, contributors and assets, and merges its latest revision (HEAD) into yours. If you were only behind, it fast-forwards instead of writing a merge revision, and if you already have everything, your text stays as it is. You can also merge by revision ID if both revisions are already in the local store:

```sh
verso merge <rev_id>
```

Merges never stop for you to resolve conflict markers, so review the result. Most overlapping edits are auto-resolved (keep-both, whitespace, sub-line, superset). The rare case where both sides edit the exact same words differently is resolved by last-writer-wins: the revision with the later timestamp wins. If both sides changed, to different text, and either has more than 2,000 changed lines (added plus removed), the later revision wins for the whole document instead. The losing text is always recoverable from the revision history via `verso show`.

`verso merge` refuses to merge two histories that share no common ancestor, since the result would interleave or drop text. Pass `--allow-unrelated` if you really mean to combine two separate documents. If either is longer than 2,000 lines, the merge keeps only the later one.

### Share and sync

Share a document to a server:

```sh
verso share draft.md --server https://vso.pub
```

This uploads all revisions, comments, suggestions and referenced attachments to the server, along with contributors' names and email addresses, saves the remote as `origin`, and prints a shareable URL. The server is taken from `--server` (or a server argument), the document's configured remote, `VERSO_SERVER`, or `default_server` in your user config, in that order. If none is set, `verso share` asks before publishing to the public default `https://vso.pub`. It also asks before using `default_server`. In non-interactive use it fails unless you pass `--yes`.

To take it down again, run `verso unshare draft.md`. It deletes the document from the server and keeps your file and its history. Copies that others have pulled remain. Only you can do this: `verso share` saves a secret key for it in `~/.verso/owner-keys.jsonl`. Back that file up, as nobody can recover a lost key. Documents shared with a version of verso from before `verso unshare` have no key, so it can't delete them.

Servers you use often can be named once in `~/.verso/config.toml`:

```toml
default_server = "local"   # a URL or a name below

[servers]                  # server base URLs, not document (/d/...) URLs
local = "http://localhost:3894"
staging = "https://staging.example"

[author]                   # optional; for new documents, when VERSO_AUTHOR_* aren't set
name = "Alice Author"
email = "alice@example.com"
```

Then `verso share draft.md --server local` publishes to `http://localhost:3894`. A value containing `://` is always treated as a URL. An unknown name is an error; verso never falls back to another server.

Push and pull revisions after sharing:

```sh
verso push draft.md     # push new revisions, comments and suggestions to origin
verso pull draft.md     # pull new revisions, comments and suggestions from origin
```

If both sides have new revisions, `verso pull` doesn't merge them. It prints the `verso merge` command to run; then push again.

`verso pull` also accepts a share URL (`verso pull https://vso.pub/d/<doc-id>/draft`), which downloads a document someone shared with you into `~/verso/`, or updates the copy you already have.

Manage remotes (the `.md` path goes before the action, and can be left out when the directory holds one document):

```sh
verso remote add origin https://my-server.example --doc-id <id>
verso remote list
verso remote remove origin
```

### Another author for some folders

To use a work email for some documents and a personal one for the others, add rules to `~/.verso/config.toml`:

```toml
[author]
name = "Alice Author"
email = "alice@personal.example"

[[author_rules]]
path = "~/work/"           # a folder, or a single .md file
email = "alice@work.example"
```

New documents anywhere under `~/work/` then get the work email. The name is that of `[author]` unless the rule has a `name`. If several rules match, the one with the longest path wins. `VERSO_AUTHOR_*` comes before the rules, and so does the author that a document already has saved. `verso config draft.md list` shows which one applies.

To switch documents that you already have, run `verso config authors`. It lists the ones whose saved author differs from what the rules give, and asks before it changes them:

```
$ cd ~/work
$ verso config authors --under .
budget.md    alice@personal.example -> alice@work.example
plan.md      alice@personal.example -> alice@work.example
Switch these 2 documents? Past revisions keep their author. [y/N]
```

To switch only some, name them: `verso config authors plan.md`.

If a document's saved author is deliberately not your usual one, a rule for that document with the same email stops the warning about it.

### Servers

The `verso` CLI works with any server that implements the [sync protocol](spec/verso-protocol.md). `vso.pub` is one such server, and its code isn't open source. There is no open-source server yet. You can write your own, and give the CLI its address with `--server`. The protocol is still a draft, so read its [known gaps](spec/verso-protocol.md#known-gaps) first.

### View in the browser

```sh
verso open draft.md
```

`verso open` shows the document in a local viewer and editor. Documents from any directory share one background server at `http://127.0.0.1:3773`, started when you first need it; `verso daemon status` and `verso daemon stop` control it. By default a browser needs a session from `verso open`, and scripts send `Authorization: Bearer $(verso daemon token)`. Browsers share cookies between ports, so another server you visit on `127.0.0.1` can receive that session.

While it runs, that server also keeps your shared documents in sync: what you commit is pushed, and comments and revisions from the remote arrive by themselves. Uncommitted edits are never sent or overwritten. For documents that got their remote any other way than by `verso share`, or before you had this server, it uploads nothing until you agree: `verso daemon start` asks, and `verso daemon allow` or `keep-local` answers for a document. `verso daemon exclude draft.md` turns this off for a document. To only receive, and publish with `verso push` when you're ready, put this in `.verso.<stem>/config.toml` (if it already has a `[sync]` section, add the line there):

```toml
[sync]
auto_push = false
```

To serve only some documents, or on another port, run a server of your own:

```sh
verso serve --no-open
```

`verso serve` runs in your terminal until you stop it. It is a local viewer and editor for the document in the current directory, at `http://localhost:3773` by default (`--port` changes it). Without `--no-open` it also opens your browser. Pass a path to serve another document or a folder of documents, or `--workspace <dir>` to serve every document under a directory. Comments and suggestions you make in the browser are written to the local store, and edits to the `.md` file show up live. Pages from other sites can't read or change your documents through it, but any program on your computer can, unless you pass `--auth` to require a token.

### Comments

Commit first, then comment on a line, or on an exact piece of text:

```sh
verso comment add "Needs an intro" --line 1
verso comment add "Friendlier wording?" --quote "First paragraph."
```

List open comments (`--all` includes resolved ones), reply, and resolve:

```sh
verso comment list
verso comment add "Agreed, adding one" --reply-to <comment-id>
verso comment resolve <comment-id>
```

Comment IDs can be abbreviated to any unique prefix.

### Suggestions

Suggest a replacement for a line, or for an exact piece of text:

```sh
verso suggest create -l 1 "# A Better Title"
verso suggest create --quote "First paragraph." "Opening paragraph."
```

List pending suggestions (`--all` includes accepted and rejected ones):

```sh
verso suggest list
```

Apply a suggestion (modifies the working copy):

```sh
verso suggest apply <suggestion-id>
verso suggest apply <suggestion-id> --commit   # also auto-commits
```

Reject a suggestion without changing the document:

```sh
verso suggest reject <suggestion-id>
verso suggest reject <suggestion-id> --reason "Too informal"   # also records why
```

Suggestion IDs can be abbreviated to 8+ characters if unambiguous.

### Edit in batches

Apply several edits and commit them as one revision. If any of them doesn't match, nothing changes:

```sh
echo '[
  { "exact": "First paragraph.", "replacement": "Opening paragraph." },
  { "exact": "An aside.", "replacement": "" }
]' | verso apply - -m "Tighten the intro"
verso apply edits.json --dry-run   # only show the diff
```

### Check status

```sh
verso status
```

Shows the current revision, whether the working copy has uncommitted changes, counts of comments and suggestions, and who your next commit will be by.

### Use verso from an AI app

`verso mcp` lets an app that supports the [Model Context Protocol](https://modelcontextprotocol.io) create, read, review and edit documents. Add it to the app's MCP configuration:

```json
{
  "mcpServers": {
    "verso": { "command": "verso", "args": ["mcp"] }
  }
}
```

If the app doesn't find `verso`, use its full path as `command`. The tools create documents, or start tracking a Markdown file you have, read documents and their history, add comments and suggestions, resolve comments, accept or reject suggestions, and edit the text. Each edit or accepted suggestion is committed as a revision, and refused while you have uncommitted changes. Everything stays on your machine until you run `verso push`, unless the daemon is syncing the document. Then it is pushed automatically, unless you set `auto_push = false`.

The changes are recorded as yours. Use `"args": ["mcp", "--agent", "claude"]` to record which agent made them for you, or `["mcp", "--author", "Review Bot <bot@example.com>"]` for an identity of its own.

### Other commands

| Command | What it does |
|---------|--------------|
| `verso pack [FILE] [--output <PATH>]` | Write the document, its history, comments and suggestions to a portable bundle: `<stem>.verso`, or the path you give. Merge one that comes back with `verso merge --from` |
| `verso unpack <BUNDLE>` | Recreate the document and its store next to a `.verso` bundle, and show who the next commit will be by |
| `verso validate <FILE> [--strict] [--json]` | Check the store's structure, config, objects, HEAD, assets and comments, and warn about referenced assets missing from disk and `#fragment` links to missing headings. `--strict` fails on warnings; `--json` prints findings for CI |
| `verso search <QUERY> [--dir <PATH>] [--json]` | Search the text of the documents you've used on this machine, or of those under a directory. Tolerates typos and shows the matching section and line. Quote phrases: `verso search '"token refresh"'`. Give it a document's ID or link to find where that document is on disk |
| `verso config [FILE] list [--json]` | Show the settings in effect, where each comes from and what it overrides. Outside a document, shows your own settings |
| `verso config [FILE] set author "<NAME> <<EMAIL>>"` | Set who the document's next revisions, comments and suggestions are by. Past ones keep their author |
| `verso config authors [FILE]... [--under <DIR>] [--yes]` | List the documents whose saved author isn't the one that [`author_rules`](#another-author-for-some-folders) give, and switch them if you say yes |
| `verso recent` | List documents you've recently used (not ones only viewed with `verso serve`) |
| `verso guide [topic]` | Print short workflow notes for this version: `remotes`, `anchors`, `review`, `merge`, `mcp` |
| `verso licenses` | Print verso's license, and those of the other projects' code in it |
| `verso mcp [--author "<NAME> <<EMAIL>>"]` | Run an [MCP server](#use-verso-from-an-ai-app) for AI apps |
| `verso gc --assets` | Permanently delete attachment blobs that HEAD doesn't reference, including ones older revisions still use. Asks for confirmation first; `--keep-recent <N>` also keeps blobs used by the N revisions nearest HEAD |
| `verso migrate <FILE>` | Convert a `.verso/` store from an early pre-release build to the per-file format |

Run `verso <command> --help` for the full options of any command.

### What's on disk

```
my-project/
  draft.md             # your working copy — edit this
  .verso.draft/        # per-document store (suffix = filename stem)
    HEAD               # current revision ID
    config.toml        # spec version, author, merge settings, asset directories, [remotes]
    objects/           # content-addressed revisions
    asset-blobs/       # content-addressed attachment blobs
    comments.jsonl     # comments and suggestions (append-only)
    contributors.jsonl # contributor identities (append-only)
```

The `.verso.<stem>/` directory is the internal store for a given document — one store per file, so multiple verso documents can coexist in the same directory without colliding. Your Markdown file is always a plain, readable `.md` — if you delete the store directory, you still have your document.

## Design Goals

- Local-first authoring with web-based review
- Deterministic merges via line-based 3-way merge
- Long-term portability

## Key Concepts

The full definitions are in the [format specification](spec/verso-spec.md), the [sync protocol](spec/verso-protocol.md) and the [CLI reference](spec/verso-cli.md).

- **Revisions** form an immutable graph with deterministic IDs (SHA256 of canonicalized content + parents + metadata)
- **Comments & Suggestions** use dual anchoring (position + quote/context) with fuzzy re-anchoring across revisions
- **Sync** follows a push/pull replica model that copies the full history

## Contributing

Contributions are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for dev setup, workspace layout, and the check suite (`just check`) that CI runs. Security-relevant reports should follow [SECURITY.md](SECURITY.md).

## License

Licensed under the [MIT License](LICENSE). The `verso` program contains code from other projects, under the licenses in [THIRD-PARTY-NOTICES.txt](crates/verso-cli/THIRD-PARTY-NOTICES.txt); `verso licenses` prints them.
