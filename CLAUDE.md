## Project Overview

**verso** is a portable, Markdown-native document format with deterministic revision history, comments, suggestions, and optional hosted collaboration. Local-first authoring, deterministic merges, long-term portability.

## Repository Structure

Cargo workspace with three crates + a Svelte SPA. The hosted server (`vso.pub`) is a separate, closed-source project that implements `spec/verso-protocol.md`:

- `spec/verso-spec.md` — document format specification
- `spec/CHANGES.md` — change history of the format specification
- `spec/fixtures/` — conformance cases as JSON, for any language; its README describes them
- `spec/verso-protocol.md` — sync protocol (GraphQL wire protocol, authorization, live sessions)
- `spec/sync.graphql` — the sync schema, identical to the block in protocol §3.2 (tests check both, and the CLI's requests against it)
- `spec/api/` — draft of the document API as a GraphQL schema that extends `sync.graphql`, and its rules (tests check that it is valid, that what `verso serve` and the daemon serve is the same, and that it covers the routes of `verso serve`)
- `spec/verso-cli.md` — CLI reference (commands, config, exit codes)
- `crates/verso-core/` — shared library (canon, objects, store, merge, reanchor, blocks)
- `crates/verso-api/` — the document API (`spec/api/`) as GraphQL resolvers over any storage
- `crates/verso-cli/` — CLI binary (`verso` command)
- `ui/` — Svelte 5 + Vite SPA (viewer/editor, embedded into CLI)

### verso-core
- `src/canon.rs` — Markdown canonicalization (7 steps) + content hashing
- `src/objects.rs` — Revision, Comment, Suggestion structs + deterministic ID computation
- `src/store.rs` — On-disk `.verso.<stem>/` directory (JSONL append-only, content-addressed objects and asset blobs)
- `src/config_edit.rs` — Changes single settings in a document's `config.toml`, keeping comments and unknown settings
- `src/merge.rs` — 3-way merge with diff3, auto-resolution, last-writer-wins
- `src/reanchor.rs` — Anchor re-anchoring algorithm
- `src/follow.rs` — Re-anchors to each revision on the way when a pull or merge brings several (spec §14.10)
- `src/tables.rs` — Finds tables, and compares what is around a match in a table with what was around the anchored text (for `reanchor.rs`)
- `src/rejected.rs` — Finds the text of a rejected suggestion in `HEAD`, for its author to accept it after all
- `src/blocks.rs` — Splits a document into leaf blocks, with a content-based token for each (`verso read`)
- `src/anchor.rs` — Creates anchors for new comments and suggestions
- `src/assets.rs` — Which images and other media a document shows, and the paths a revision records for them (spec §23.3); the only place that decides this
- `src/html.rs` — Reads the tags of raw HTML in Markdown
- `src/annotations.rs` — Sync rules for comments and suggestions: which record wins, and the comments digest
- `src/graph.rs` — Ancestry and merge bases
- `src/save.rs`, `src/edit.rs` — Saving an edit made against an older revision, and targeted edits
- `src/slug.rs` — Heading anchor IDs (GitHub-style slugs), shared by hosted servers and `verso validate`

### verso-api
Has only the queries so far. It must not depend on `verso-cli`: servers in other repos use it.
- `src/backend.rs` — `DocumentBackend`, what a server implements, and `DocumentState`, one document at one moment
- `src/query.rs` — The resolvers. Load everything that can't be null before returning its object (see the comment there)
- `src/types.rs` — The types of the schema. Their doc comments are served, and must be the same as in `verso.graphqls`
- `src/records.rs` — Comments, suggestions and contributors as stored, and what is filled in or left out
- `src/request.rs` — `ReadOnce`, the extension that every schema needs, and what the whole query selects: a field that is selected twice is read once, so use `selects`, not `look_ahead`
- `src/history.rs` — `Walk`, which revisions to list and in which order; REST uses it too
- `src/testing.rs` — Behavior tests for any server, at the level of GraphQL requests. Add a case here for each rule of the API, and to the list in `behavior_tests!`
- `src/memory.rs` — A backend for the crate's own tests

### verso-cli
- `src/cli.rs` — Clap CLI for every command (`verso --help` lists them)
- `src/author_rules.rs` — `[[author_rules]]` in the user config: which author the documents in a folder get
- `src/settings.rs` — `verso config`: lists the settings in effect with their sources, and sets a document's author
- `src/settings/authors.rs` — `verso config authors`: switches documents to the author that `author_rules` give
- `src/serve.rs` — `verso serve`: the document HTTP and WebSocket API, and the embedded SPA
- `src/serve/document_api.rs` — The working copy as a backend for `verso-api`, and `/graphql` of `verso serve`; the REST routes read documents through it too
- `src/daemon.rs` — The local daemon behind `verso open` and `verso daemon`
- `src/guard.rs` — Host, origin, token and session checks for both local servers
- `src/consent.rs` — Which remotes the daemon may contact and upload to, as the user decided
- `src/owner_keys.rs` — The owner keys of shared documents, in `~/.verso/owner-keys.jsonl` (protocol §3.6). They must not get anywhere else, so nothing may print one
- `src/unshare.rs` — `verso unshare`: deletes a document from its server with its owner key
- `src/coordinator.rs` — The daemon's background sync: which documents to sync and when (Active sockets, Cold sweeps, retries)
- `src/sync.rs` — Syncs one document with its remote, safely enough to run unattended
- `src/sync_line.rs` — The `Sync:` line of `verso status`: why background sync is held back, in the words of the home page
- `src/watch.rs` — One file watcher shared by all documents and browser tabs
- `src/ops.rs` — What the new, read, comment, suggest, apply, commit, status and log commands do, as functions that return data and typed errors; `cli.rs` prints the result
- `src/mcp.rs` — `verso mcp`: the MCP server on stdin and stdout, with tools that call `ops.rs`
- `src/catalog.rs` — What the daemon knows about each indexed document (state, counts, recent activity) and the events when it changes
- `src/search/` — Full-text search index over local working copies (Markdown chunker, manifest, Tantivy index), a disposable cache in `~/.verso/search/`; `address.rs` finds a document by its ID or URL; `command.rs` is the `verso search` command
- `src/index.rs` — The index of documents used on this machine: lookups and updates in `state.db`
- `src/state.rs` — Opens `~/.verso/state.db` (SQLite): schema migrations, `index.jsonl` import, change detection for the daemon
- `src/error_code.rs` — The sync server error codes the CLI acts on; each must be listed in protocol §3.4
- `src/remote_api.rs` — Every GraphQL operation the CLI sends to a sync server; tests check them, and the variables sent, against `spec/sync.graphql`
- `src/terminal.rs` — `printable`, for printing text from documents without the characters a terminal acts on
- `src/graphql.rs` — The daemon's `/graphql`: its own schema merged with the document API's, and the WebSocket transport
- `src/licenses.rs` — `verso licenses`: prints `THIRD-PARTY-NOTICES.txt`, which `just notices` generates (`scripts/notices/`)
- `src/main.rs` — Entry point

## Key Implementation Details

- Revision IDs: SHA256 of canonicalized content + sorted parents + metadata subset (`Revision::compute_id()`)
- Merges: parents sorted lexicographically, auto-merge contributor `verso-merge` (reserved, and exactly that string: it is hashed into the ID), message `auto-merge`
- Storage: `comments.jsonl` (comments and suggestions) and `contributors.jsonl` are append-only with last-record-wins per ID
- Author resolution: `[author]` in the document's `config.toml` > `VERSO_AUTHOR_NAME`/`VERSO_AUTHOR_EMAIL` > `[[author_rules]]` in `~/.verso/config.toml` > `[author]` in `~/.verso/config.toml` > git config
- Remote config: the `[remotes]` table in `.verso.<stem>/config.toml`, each entry with `url` and `doc_id`
- Server protocol: GraphQL over HTTP, revisions sent as text storage format + base64 content blobs
- Servers validate revision ID integrity on push and require fast-forward. In `ui/index.html`, ask a maintainer before changing a string marked as matched by the hosted server

### ui (verso-ui)
- Main components: TopBar, DocumentView, SourceEditor, DiffView, ReviewPanel, RevisionSidebar, OutlinePane, CommentPopover, SuggestionPopover, CommentTooltip, HomeView
- Markdown rendering: unified/remark/rehype pipeline with source position attributes
- Comment anchoring: text selection → source offset mapping → anchor with prefix/suffix

**Conventions:** use Svelte 5 runes (`$state`, `$derived`, `$effect`); no `export let`, `$:`, or `onDestroy` — use `$effect` return for cleanup.

## UI Development Workflow

Build once first, because the CLI embeds the UI: `just ui-build`, then `cargo build --bin verso`. Then use two terminals for hot reload:

**Terminal 1** — backend API (serves REST + WebSocket from a verso document):
```
target/debug/verso serve examples/demo --no-open
```

**Terminal 2** — Vite dev server (hot reload, proxies API and document requests to the backend):
```
just ui-dev
```

Open `http://localhost:5173` (not 3773). Svelte/CSS changes appear instantly via HMR. Backend changes require restarting `verso serve` (or `cargo build --bin verso` + restart).

### Running servers as an agent

3773 (the daemon and `verso serve`) and 5173 (Vite) are the default ports, so the person you're working for may be using them. Other agents may be running servers on the same machine too. When you start a server:

- **Use your own ports, never 3773 or 5173, and pass `--strict-port`** so a busy port fails loudly instead of silently moving you somewhere else. Point the Vite proxy at your backend with `VERSO_API_PORT`.
- **Record the PID of everything you start**, and stop only those PIDs. The ports below are examples; pick your own unused ones so you don't collide with another agent copying the same lines. The vite line needs `ui/node_modules` (`cd ui && npm ci` in a fresh worktree).
  ```
  T=$(mktemp -d)
  target/debug/verso serve examples/demo --no-open --port 4801 --strict-port & echo $! > "$T/serve.pid"
  (cd ui && VERSO_API_PORT=4801 exec node_modules/.bin/vite --port 4802 --strict-port) & echo $! > "$T/vite.pid"
  # ...
  kill $(cat "$T/serve.pid") $(cat "$T/vite.pid")
  ```
  Use `target/debug/verso`, not a `verso` on `PATH` (an installed copy, not this checkout's build) or `cargo run` (whose `$!` would be cargo's PID). Rebuild with `cargo build --bin verso` after backend changes; it needs `ui/dist`, so run `just ui-build` first in a fresh clone or worktree.
  The `exec` matters: without it (or via `npx` / `just ui-dev`), `$!` is a wrapper process, and killing it leaves vite running on your port.
  If you lost the PID and are sure the port is yours, stop by port: `lsof -ti tcp:<port> -sTCP:LISTEN | xargs kill`.
- **Never stop processes by name or pattern** (`pkill -f "verso serve"`, `pkill -f vite`, `killall`). `pkill -f` matches every process whose command line contains the string, so it kills the user's dev servers, other agents' servers mid-test, and (for `vite`) any `vitest` run in progress.
- **Never use the user's own daemon.** `verso open` and `verso daemon` talk to the shared daemon on 3773 in `~/.verso/`, and `verso daemon stop|restart` would stop it. Give each run your own state directory and port: `export VERSO_HOME=$(mktemp -d) VERSO_DAEMON_PORT=<your port>` (or `0` for any free one; `verso open` prints the URL), and `VERSO_HOME=… target/debug/verso daemon stop` when done. Never run `verso daemon stop|restart` without them. Tests and scripts that run `verso` at all should set `VERSO_HOME` too, so they don't add test documents to the user's `~/.verso/state.db`.
- **Leave anything you didn't start running**, even if it looks stale or holds a port you wanted.

To build for production and install the CLI (the SPA is embedded in the binary):
```
just install             # rebuilds the SPA first if anything under ui/ changed
```

## Verifying Your Work

Before opening a PR, verify — don't assume. If you can't do one of these, say so in the PR.

- **Run `just check`.** It runs the same checks as CI's main jobs.
- **Run `just notices` if `Cargo.lock` or `ui/package-lock.json` changed,** and commit the result. If it reports a license that isn't allowed, ask a maintainer; don't add it to the list yourself.
- **Review the full diff in a separate pass,** with a review tool or subagent if you have one, and address the findings.
- **Exercise the real app.** Run the changed command or UI and observe actual behavior, not just unit tests. Follow [Running servers as an agent](#running-servers-as-an-agent): your own ports with `--strict-port`, stop only PIDs you started, never `pkill -f` / `killall`.
- **For UI work, test in a real browser** against the two-terminal dev setup above (on your own ports). Any browser automation tool is fine. Exercise each behavior the PR changes, and put screenshots of the key states in the PR description.

## Review Gate (core / spec / dependencies)

Open an issue before changing anything under `spec/`, or the canonicalization, object ID or merge
logic (see [CONTRIBUTING.md](CONTRIBUTING.md)).

Changes under `crates/verso-core/`, `crates/verso-api/`, `spec/`, or any dependency manifest (`Cargo.toml`,
`Cargo.lock`, `ui/package.json`, `ui/package-lock.json`) need an **independent** review before
merge. For outside contributions that means a maintainer's; `.github/CODEOWNERS` requests it. A
maintainer's own change needs a review by someone else, or by a separate review agent that didn't
write it. Passing CI and the author's own checks are **not** sufficient: these paths hide edge
cases that behavioral checks miss. In the PR, say which you checked: offset and Unicode handling,
spec conformance, per-item cost, new dependencies.

PRs that touch none of these paths don't need it.

### Spec Changelog

A PR that changes `spec/verso-spec.md` must also add an entry at the end of `spec/CHANGES.md`.
CI fails otherwise (`.github/workflows/spec-changes.yml`). The check fires on any change to the
file, because normative constants often sit on lines with no MUST or SHOULD.

If the change has no normative effect (typo, section renumbering, clearer wording), add the
**`spec-editorial`** label to the PR and the check passes. If you can't add labels, say so in the PR and a maintainer will. Don't use the label for anything that
changes what an implementation does; a changed number or formula is never editorial. Reviewers
should check the label is justified.

Run `just spec-changes-check` locally after committing. `just changelog` is unrelated: it
generates the repo's own `CHANGELOG.md` for release notes.

## Repo Setup

After cloning, run `just setup` to point `core.hooksPath` at `.githooks/`. The pre-commit hook runs `just fmt-check`; the pre-push hook runs `just fmt-check && just lint`. Tests and the UI build only run via the full `just check` and in CI — run `just check` yourself before pushing anything you want to be confident about.

## Not Yet Implemented

- Live editing sessions

## Design Context

Read `.impeccable.md` (UI design principles and palette) before changing how the UI looks.
