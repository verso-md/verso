# Contributing to verso

Thanks for your interest in contributing! This document covers the basics of getting a working checkout, the layout of the codebase, and the conventions used for changes.

## Dev setup

Prerequisites:

- Rust 1.89 or newer (stable) — `rustfmt` and `clippy` components
- [`just`](https://github.com/casey/just) — task runner
- [`cargo-nextest`](https://nexte.st/) — `cargo install cargo-nextest`
- Node.js 24.15 or newer 24.x, 22.22.2+ or 26+ (for the UI)

Clone the repo and run the one-time setup, which configures the `.githooks` path so pre-commit and pre-push checks run locally:

```sh
just setup
```

Before opening a PR, run the full check suite:

```sh
just check
```

This builds the UI if it changed, then runs `ui-check` (svelte-check), `ui-test` (vitest), `fmt-check`, `lint` (clippy with `-D warnings`), and `test` (nextest, and the doctest of `verso-api`) — the same checks CI runs, there split into parallel jobs. Individual targets (`just fmt`, `just fmt-check`, `just lint`, `just test`, `just build`, `just ui-build`, `just ui-check`, `just ui-test`) are available while iterating.

The local git hooks are a fast subset, not a full gate: the pre-commit hook runs `just fmt-check`, and the pre-push hook runs `just fmt-check && just lint`. Tests and the UI build only run in the full `just check` and in CI, so run `just check` before pushing anything you want to be confident about.

If you add, update or remove a dependency in `Cargo.lock` or `ui/package-lock.json`, also run `just notices` and commit the result. It rewrites `crates/verso-cli/THIRD-PARTY-NOTICES.txt`, the licenses that ship with the binary, and needs `cargo install --locked cargo-about@0.9.3 --features cli`. It fails if a dependency's license isn't on the allowed list; [Third-party notices](docs/dev/releasing.md#third-party-notices) says what to do then.

## Workspace layout

verso is a Cargo workspace with three Rust crates plus a Svelte SPA:

- `crates/verso-core/` — shared library: canonicalization, objects, on-disk store, 3-way merge, anchor re-anchoring
- `crates/verso-api/` — the document API as GraphQL resolvers, for `verso serve`, the daemon and other servers
- `crates/verso-cli/` — the `verso` CLI binary
- `ui/` — Svelte 5 + Vite SPA (embedded into the CLI binary from `ui/dist` at compile time)
- `spec/verso-spec.md` — document format specification
- `spec/CHANGES.md` — change history of the format specification
- `spec/verso-protocol.md` — sync protocol (GraphQL wire protocol, authorization, live sessions)
- `spec/sync.graphql` — the sync schema, identical to the block in the protocol's section 3.2
- `spec/api/` — draft of the document API, as a GraphQL schema that extends the sync schema
- `spec/verso-cli.md` — CLI reference

For an orientation of the codebase and key implementation details, see [`CLAUDE.md`](CLAUDE.md). For the document format itself, see [`spec/verso-spec.md`](spec/verso-spec.md).

## UI dev workflow

For fast iteration on the frontend, run the backend API and the Vite dev server in separate terminals:

**Terminal 1** — backend (serves REST + WebSocket from a verso document). This runs the `verso` built from your checkout, so `ui/dist` must exist first (`just ui-build`):

```sh
cargo run --bin verso -- serve examples/demo --no-open
```

**Terminal 2** — Vite dev server with HMR (proxies `/api` to the backend):

```sh
just ui-dev
```

Open `http://localhost:5173` (not `3773`). Svelte/CSS changes hot-reload instantly. Backend changes require restarting the `cargo run` command in terminal 1.

Running a second, throwaway setup alongside this one (for example from a script or an agent)? Use other ports with `--strict-port`, point the Vite proxy at the backend with `VERSO_API_PORT=<port>`, and stop it by the PIDs you recorded, never with `pkill -f` or `killall`. See [Running servers as an agent](CLAUDE.md#running-servers-as-an-agent).

To install the CLI from source:

```sh
just install
```

The SPA is embedded from `ui/dist` at compile time, so `just install` and `just update` rebuild it first if anything under `ui/` changed since the last build. `cargo build` and `cargo install` don't: run `just ui-build` before them.

Svelte conventions: use Svelte 5 runes (`$state`, `$derived`, `$effect`). Do not use `export let`, `$:`, or `onDestroy` — use the cleanup return from `$effect` instead.

## Branch and PR conventions

- Target branch: `main`.
- Open a PR from a topic branch. PRs are squash-merged, so the PR title becomes the commit message on `main`.
- Use a PR title in the form used by recent history, e.g. `Fixes #123: Short description of the change`. Bare descriptions without an issue number are fine for small changes that don't track to an issue.
- Keep PRs focused. Unrelated cleanups belong in their own PR.
- CI runs everything in `just check` on every PR, plus a WASM check, a crates.io dry run and a check of the third-party notices; all of it must pass before merge.

## Scope of acceptable contributions

In the current state of the project:

- **Bug fixes and small features are welcome.** Open a PR directly.
- **Format or spec changes need discussion first.** The on-disk layout, canonicalization rules, and revision ID computation are what make deterministic merges across independent replicas possible. Open an issue to discuss before changing anything under `spec/` or the canonicalization, object ID, or merge logic in `verso-core`.
  A PR that changes `spec/verso-spec.md` also needs an entry at the end of `spec/CHANGES.md`, or the `spec-editorial` label if it has no normative effect. If you can't add labels, ask for it in the PR.
- **Large refactors or new subsystems** — open an issue first so we can agree on the shape of the change before you invest time.

If you're unsure whether a change falls in the first or second bucket, open an issue and ask.

## Reporting bugs

File an issue at <https://github.com/verso-md/verso/issues/new/choose>; the bug report form asks for the details below. For bugs, include the `verso --version`, the OS, the command(s) you ran, and what you expected versus what happened. A minimal reproducer (ideally a small `.md` file plus a sequence of `verso` commands) is the most helpful thing you can provide.
