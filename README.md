# verso

A portable, Markdown-native document format with deterministic revision history, comments, suggestions, and optional hosted collaboration.

> **Status: early/experimental.** verso is pre-release and under active development. The on-disk and wire formats are **subject to change** before stabilizing. There is no release yet, so build from source. **Live/real-time editing is not implemented.** Local authoring, commits, merges, comments, and suggestions work today; expect rough edges and breaking changes.
>
> `vso.pub` has no accounts: anyone with a document's link can read and edit it. Size caps and rate limits apply. Don't upload sensitive content.

## Quick example

```sh
echo "# My Document" > draft.md
verso new draft.md                                   # start tracking draft.md
echo "First paragraph." >> draft.md && verso commit -m "First draft"
verso share draft.md --server https://vso.pub        # upload and print a review link
verso pull draft.md                                  # later: fetch comments and edits
```

verso records an author on every revision and comment, taken from `git config user.name`/`user.email` or the `VERSO_AUTHOR_NAME`/`VERSO_AUTHOR_EMAIL` environment variables, so set one of those first.

Reviewers open the link in a browser, comment, and suggest edits. `verso pull` brings their comments and revisions back into your local copy. [Getting Started](#getting-started) covers installing verso and each step in more detail.

## Why verso?

Today, writing a document and getting feedback on it means choosing between two broken workflows:

**Markdown + Git** gives you local-first authoring, plaintext portability, and version history — but review happens in a completely separate system (GitHub PRs, email threads, shared docs). Comments live in a web UI, disconnected from the document. They don't travel with the file, they don't survive a platform migration, and they're lost if the service shuts down.

**Google Docs / Word** gives you inline comments, suggestions, and real-time collaboration — but the document is trapped in a proprietary format on someone else's server. You can't work offline-first, you can't meaningfully diff versions, and you don't own your revision history.

verso is built on the idea that **review metadata — comments, suggestions, revision history — belongs to the document, not to a platform.** A verso document is a Markdown file with a portable revision DAG, where comments and suggestions are anchored to the text and travel with it through merges, syncs, and format changes.

What makes this possible:

- **Deterministic revision IDs.** Revisions are content-addressed (SHA256 of canonicalized content + parents + metadata). Two people who independently merge the same branches get the same result, byte for byte. No central server needed to establish truth.
- **Anchored review state.** Comments and suggestions use dual anchoring — character position plus surrounding text context — so they survive edits across revisions via fuzzy re-matching. They're part of the document, not a sidecar in some SaaS database.
- **Graceful degradation.** If every tool in the verso ecosystem disappeared tomorrow, you'd still have readable Markdown files. The format is designed to be durable in a way that `.gdoc` and `.docx` are not.
- **LLM-native.** Because verso documents are plain Markdown files on disk with a CLI for revision control, AI coding agents can participate directly in the authoring workflow. An LLM agent like Claude Code can edit the `.md` file locally, run `verso commit` to snapshot a revision, and `verso push` to sync — no browser automation, no API wrappers, no proprietary format parsing. The document format is the interface, and it's one that LLMs already understand.

The target workflow: write locally in your editor (or let an AI agent write for you), commit revisions, share a link for web-based review, pull comments back, revise, push — with the full review conversation preserved in the document's history, not locked in a platform.

## Getting Started

### Install

> **Note:** verso is not yet published to crates.io, so `cargo install verso` won't work. Build from source.

Prerequisites:

- Rust 1.89 or newer (`rustup update stable`)
- Node.js 24 and npm, to build the web UI that's embedded in the `verso` binary
- Optionally, [`just`](https://github.com/casey/just)

The web UI must be built before the Rust crates, because `cargo build` embeds `ui/dist` into the binary. With `just`:

```sh
git clone https://github.com/verso-md/verso
cd verso
just ui-build
cargo build --release
```

`just build-all` does both steps, but builds in debug mode.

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

> On first run, verso pulls your name and email from `git config`. You can also set them directly in `.verso.<stem>/config.toml` under `[author]`.

### Edit and commit

Edit your Markdown file with any editor, then snapshot a revision:

```sh
verso commit -m "First draft"
```

verso canonicalizes the content (normalizes whitespace, line endings, Unicode NFC) and stores a new immutable revision. If nothing changed, it tells you.

When the current directory contains exactly one verso document, per-document commands (`commit`, `status`, `read`, `log`, `diff`, `show`, `merge`, `comment`, `suggest`, `gc`, `pack`, `remote`) infer the file automatically — pass the `.md` path explicitly when you have more than one document in the same directory. `share`, `push`, `pull`, `validate`, `bundle-push`, `bundle-pull` and `migrate` always take the `.md` path.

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

If two lines of editing diverge from a common ancestor, merge them by pointing at the other repo:

```sh
cd my-copy
verso merge ../their-copy
```

This copies missing objects from the other repo and merges its HEAD into yours. You can also merge by revision ID if both revisions are already in the local store:

```sh
verso merge <rev_id>
```

All merges produce clean output automatically. Most overlapping edits are auto-resolved (keep-both, whitespace, sub-line, superset). The rare case where both sides edit the exact same words differently is resolved by last-writer-wins: the revision with the later timestamp wins. If both sides changed, to different text, and either has more than 2,000 changed lines (added plus removed), the later revision wins for the whole document instead. The losing text is always recoverable from the revision history via `verso show`.

`verso merge` and `verso bundle-pull` refuse to merge two histories that share no common ancestor, since the result would interleave or drop text. Pass `--allow-unrelated` if you really mean to combine two separate documents. If either is longer than 2,000 lines, the merge keeps only the later one.

### Share and sync

Share a document to a server:

```sh
verso share draft.md --server https://vso.pub
```

This uploads all revisions and comments to the server, saves the remote as `origin`, and prints a shareable URL. The server is taken from `--server` (or a server argument), the document's configured remote, `VERSO_SERVER`, or `default_server` in your user config, in that order. If none is set, `verso share` asks before publishing to the public default `https://vso.pub`. It also asks before using `default_server`. In non-interactive use it fails unless you pass `--yes`.

Servers you use often can be named once in `~/.verso/config.toml`:

```toml
default_server = "local"   # a URL or a name below

[servers]                  # server base URLs, not document (/d/...) URLs
local = "http://localhost:3894"
staging = "https://staging.example"

[author]                   # optional; used when VERSO_AUTHOR_* aren't set
name = "Alice Author"
email = "alice@example.com"
```

Then `verso share draft.md --server local` publishes to `http://localhost:3894`. A value containing `://` is always treated as a URL. An unknown name is an error; verso never falls back to another server.

Push and pull revisions after sharing:

```sh
verso push draft.md     # push new revisions to origin
verso pull draft.md     # pull new revisions and comments from origin
```

`verso pull` also accepts a share URL (`verso pull https://vso.pub/d/<doc-id>/draft`), which downloads a document someone shared with you.

Manage remotes (the `.md` path goes before the action, and can be left out when the directory holds one document):

```sh
verso remote add origin https://my-server.example --doc-id <id>
verso remote list
verso remote remove origin
```

### Servers

The `verso` CLI works with any server that implements the [sync protocol](spec/verso-protocol.md). `vso.pub` is one such server, and its code isn't open source. You can write your own, and give the CLI its address with `--server`. The protocol is still a draft; it lists its [known gaps](spec/verso-protocol.md#known-gaps).

### View in the browser

```sh
verso open draft.md
```

`verso open` shows the document in a local viewer and editor. Documents from any directory share one background server at `http://127.0.0.1:3773`, started when you first need it; `verso daemon status` and `verso daemon stop` control it. Only browsers opened with `verso open` can use it; scripts send `Authorization: Bearer $(verso daemon token)`.

To serve only some documents, or on another port, run a server of your own:

```sh
verso serve --no-open
```

`verso serve` runs in your terminal until you stop it. It is a local viewer and editor for the document in the current directory, at `http://localhost:3773` by default (`--port` changes it). Without `--no-open` it also opens your browser. Pass a path to serve another document or a folder of documents, or `--workspace <dir>` to serve every document under a directory. Comments and suggestions you make in the browser are written to the local store, and edits to the `.md` file show up live. Pages from other sites can't use the server; pass `--auth` to also require a token.

### Comments

Comment on a line, or on an exact piece of text:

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

Suggest a replacement for a specific line:

```sh
verso suggest create -l 1 "# A Better Title"
```

List all suggestions:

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

### Check status

```sh
verso status
```

Shows the current revision, whether the working copy has uncommitted changes, and counts of comments and suggestions.

### Other commands

| Command | What it does |
|---------|--------------|
| `verso pack [FILE]` | Write the document, its history, comments and suggestions to a portable `<stem>.verso` bundle |
| `verso unpack <BUNDLE>` | Recreate the document and its store next to a `.verso` bundle |
| `verso bundle-push <FILE> <OUTPUT>` / `verso bundle-pull <FILE> <BUNDLE>` | Exchange revisions through bundle files instead of a server |
| `verso validate <FILE> [--strict] [--json]` | Check the store's structure, config, objects, HEAD, assets and comments, and warn about referenced assets missing from disk and `#fragment` links to missing headings. `--strict` fails on warnings; `--json` prints findings for CI |
| `verso recent` | List documents you've recently used (not ones only viewed with `verso serve`) |
| `verso guide [topic]` | Print short workflow notes for this version: `remotes`, `anchors`, `review`, `merge` |
| `verso gc --assets` | Permanently delete attachment blobs that HEAD doesn't reference, including ones older revisions still use. Asks for confirmation first; `--keep-recent <N>` also keeps blobs used by the N revisions nearest HEAD |
| `verso migrate <FILE>` | Convert a legacy `.verso/` store to the per-file format |

Run `verso <command> --help` for the full options of any command.

### What's on disk

```
my-project/
  draft.md             # your working copy — edit this
  .verso.draft/        # per-document store (suffix = filename stem)
    HEAD               # current revision ID
    config.toml        # author, filename, spec version, [remotes]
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

- **Revisions** form an immutable DAG with deterministic IDs (SHA256 of canonicalized content + parents + metadata)
- **Comments & Suggestions** use dual anchoring (position + quote/context) with fuzzy re-anchoring across revisions
- **Sync** follows a push/pull replica model with full DAG replication

## Contributing

Contributions are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for dev setup, workspace layout, and the check suite (`just check`) that CI runs. Security-relevant reports should follow [SECURITY.md](SECURITY.md).

## License

Licensed under the [MIT License](LICENSE).
