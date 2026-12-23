# Design: local state database (`state.db`)

> **Phase 1 is implemented**, in `crates/verso-cli/src/state.rs` and `index.rs`. The summary and activity tables of phases 2 and 3 are not. Where this differs from the code, the code is right.
>
> It refers to `local-daemon.md`, the plan for the background daemon, which is not published.

**Status:** draft, 2026-12-18. **Owner:** Stephen Spalding. **Decision needed:** approve adding bundled `rusqlite` to `verso-cli`, moving pins from `config.toml` into `state.db`, and landing Phase 1 ahead of `local-daemon` and `cli-search`.

## Summary

Replace `~/.verso/index.jsonl` with a WAL-mode SQLite database at `<state_dir>/state.db` using bundled `rusqlite`, leaving per-document `.verso.<stem>/` stores on JSONL. Cost: one C-backed crate in `verso-cli`, a one-time `index.jsonl` import, and schema migration plumbing.

## Why `index.jsonl` stops fitting

As of 2026-12-18, `crates/verso-cli/src/index.rs` tracks touched documents in `~/.verso/index.jsonl` (`path`, `slug`, `last_seen`, `doc_id`, `remote_url`), deduplicating by `path` with last-record-wins semantics and no file lock. That layout was enough for `verso recent` and `verso pull` URL lookups.

Two planned features change what the global index has to hold:

1. **The local daemon (`docs/dev/plans/local-daemon/local-daemon.md`) changes the primary key from `path` to `local_id`.** Stable `/d/<local_id>` routes survive file moves through a relocate flow that updates `path` while keeping the same `local_id`. An append-only log keyed by `path` leaves the old path behind as a ghost entry unless it switches deduplication to `local_id`, adds tombstones for forget and archive actions, and runs compaction under an exclusive lock.
2. **Multiple processes write mutable per-document state concurrently.** The daemon and CLI commands (`verso open`, `verso commit`, `verso comment`, `verso suggest`, `verso share`, `verso recent`, `verso search`) need unique `local_id` allocation, unique canonical `path` enforcement, `doc_id` lookups, user flags (`pinned`, `excluded`, `archived`), LRU activity timestamps (`last_opened`, `last_local_commit`, `last_remote_activity`), and later derived caches for cold-document summaries and a cross-document activity inbox.

Keeping `index.jsonl` forces Phase 1 of `local-daemon` to build `index.lock`, read-check-append collision handling, tombstones, and compaction, while splitting pins into `config.toml` and pushing future caches into more ad-hoc JSON and lock files.

## Goals and non-goals

### Goals

- Store user-local document registry state in `<state_dir>/state.db` (default `~/.verso/state.db`, overridden by `VERSO_HOME`) with safe concurrent access across the daemon and CLI processes.
- Preserve per-document `.verso.<stem>/` stores as the sole canonical source of truth for revisions, comments, suggestions, and contributors, with zero database dependency in `verso-core`.
- Enforce `local_id` and canonical `path` uniqueness in SQLite, supporting relocate, forget, archive, pin, and exclude without tombstones or custom compaction.
- Separate durable local registry tables from disposable cache tables so cache rebuilds never drop `local_id` assignments, pins, exclusions, or inbox read markers.
- Migrate existing `~/.verso/index.jsonl` entries automatically on first open with zero manual steps.
- Expose a clean module API in `crates/verso-cli/src/state_db.rs` (replacing `index.rs`) shared by CLI commands, `verso search`, and the local daemon.

### Non-goals

- Replacing `.verso.<stem>/comments.jsonl`, `.verso.<stem>/contributors.jsonl`, or content-addressed `objects/` with SQLite. Per-document stores stay plain text and immutable files so they remain Git-friendly, cloud-sync safe, and conformant with `spec/verso-spec.md`.
- Replacing Tantivy or the vector store in `docs/dev/plans/cli-search/cli-search.md`. `verso search` continues using `<state_dir>/search/` and reads its default document list from `state.db` instead of `index.jsonl`.
- Choosing a database for hosted servers.
- Moving human-edited preferences (`[author]`, `[servers]`, `default_server`, `[daemon] max_active_sync`, `[search.embeddings]`) out of `<state_dir>/config.toml`.

## Architecture

### State directory, isolation, and file permissions

`VERSO_HOME` (when set and non-empty, otherwise `~/.verso/`) holds user-level state:

- `<state_dir>/config.toml`: human-edited user configuration.
- `<state_dir>/state.db` (plus `-wal` and `-shm` while open): SQLite database for the local document registry and daemon caches.
- `<state_dir>/daemon.*` and `<state_dir>/search/`: daemon runtime files and search caches defined in their respective plans.

Isolation matches `local-daemon.md`: tests, e2e suites, and isolated agent runs set `VERSO_HOME` to a temporary directory, and standalone `verso serve` never opens `state.db` for writes. When creating `<state_dir>` or `state.db`, set owner-only permissions (`0700` on the directory and `0600` on `state.db` on Unix) so local document paths are not world-readable on shared hosts.

### Connection setup, concurrency, and migrations

Every CLI invocation and daemon worker opens the same `state.db` directly via `rusqlite` (`features = ["bundled"]`), so the CLI works identically whether the daemon is running or stopped. Each connection runs four pragmas on open:

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA busy_timeout = 5000;
PRAGMA foreign_keys = ON;
```

- **Multi-process safety:** WAL allows concurrent readers alongside one writer, and `busy_timeout = 5000` serializes concurrent CLI and daemon writes without an external `index.lock` file.
- **Async integration:** `rusqlite` is synchronous. Short CLI commands call it directly. Inside the async daemon (`#[tokio::main]`), database calls run under `tokio::task::spawn_blocking` (matching the Tantivy pattern in `cli-search.md`) using a small connection pool or dedicated writer connection.
- **Schema migrations:** Tracked with `PRAGMA user_version` (`1` for Phase 1, `2` for Phase 2, `3` for Phase 3). Migrations run inside `BEGIN IMMEDIATE` transactions so two processes opening an older database at the same moment never race on DDL. If a connection opens a `user_version` higher than the binary supports, it fails with a clear upgrade error instead of corrupting state.
- **Timestamps:** All timestamp columns store UTC RFC 3339 strings normalized to millisecond precision (`%Y-%m-%dT%H:%M:%S%.3fZ`, matching `now_iso8601()` in `crates/verso-cli/src/time.rs`) so lexicographic ordering matches chronological ordering.
- **Error policy:** Background index updates from ordinary CLI commands (`verso commit`, `verso status`, `verso show`) keep the existing best-effort contract from `index.rs` (log a warning to stderr on failure rather than aborting a document commit). Explicit registry and daemon commands (`verso open`, `verso recent`, `verso daemon ...`) surface database errors directly.

### Phased schema

#### Schema v1 (Phase 1: durable local registry)

Replaces `index.jsonl` and `index.lock`.

```sql
CREATE TABLE documents (
    local_id              TEXT PRIMARY KEY,          -- random 12-char base62
    path                  TEXT NOT NULL UNIQUE,      -- canonical absolute path
    slug                  TEXT NOT NULL,             -- filename stem (updated on relocate)
    doc_id                TEXT,                      -- remote server doc_id (not unique)
    remote_url            TEXT,                      -- default remote base URL

    pinned                INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    excluded              INTEGER NOT NULL DEFAULT 0 CHECK (excluded IN (0, 1)),
    archived              INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1)),

    last_seen             TEXT NOT NULL,             -- any CLI touch (`verso recent`)
    last_opened           TEXT,                      -- browser tab open
    last_local_commit     TEXT,                      -- local commit timestamp
    last_remote_activity  TEXT,                      -- remote update seen by sync or sweep

    last_activity_at      TEXT GENERATED ALWAYS AS (
        NULLIF(
            MAX(
                COALESCE(last_opened, ''),
                COALESCE(last_local_commit, ''),
                COALESCE(last_remote_activity, '')
            ),
            ''
        )
    ) STORED
);

CREATE INDEX idx_documents_doc_id    ON documents(doc_id) WHERE doc_id IS NOT NULL;
CREATE INDEX idx_documents_last_seen ON documents(last_seen DESC);
CREATE INDEX idx_documents_lru       ON documents(pinned DESC, last_activity_at DESC)
    WHERE excluded = 0 AND archived = 0;
```

Notes on invariants and queries:

- **Path canonicalization:** Call `std::fs::canonicalize()` before writing `path` (falling back to lexical normalization only if the file does not yet exist on disk) so symlinks, `..` segments, and macOS `/tmp` versus `/private/tmp` map to one row.
- **`doc_id` is indexed, not unique:** A user can have two local working copies of the same shared document in different directories. `find_by_doc_id` orders by `last_seen DESC LIMIT 1`, matching `index.rs`.
- **Upsert:** `INSERT INTO documents (...) VALUES (...) ON CONFLICT(path) DO UPDATE SET slug = excluded.slug, last_seen = excluded.last_seen, doc_id = COALESCE(excluded.doc_id, documents.doc_id), remote_url = COALESCE(excluded.remote_url, documents.remote_url)` preserves `local_id`, `pinned`, `excluded`, `archived`, and existing remote bindings in one statement. On the rare collision of a freshly generated `local_id`, retry generation up to a fixed limit.
- **Relocate:** `UPDATE documents SET path = ?, slug = ? WHERE local_id = ?` updates the file location while preserving `/d/<local_id>`.
- **Forget:** `DELETE FROM documents WHERE local_id = ?` removes the entry and cascades to derived cache rows.
- **Active LRU query (`local-daemon`):** `SELECT * FROM documents WHERE excluded = 0 AND archived = 0 AND remote_url IS NOT NULL ORDER BY pinned DESC, last_activity_at DESC LIMIT ?`.
- **Default search scope (`cli-search`):** `SELECT path FROM documents WHERE archived = 0`.

#### Schema v2 (Phase 2: disposable summary cache, ships with `local-daemon` Phase 2a)

Allows the daemon to render `/` immediately on restart with last known sync status and cold-document counts, then refresh stale entries in the background. Safe to clear with `DELETE FROM document_summaries` at any time.

```sql
CREATE TABLE document_summaries (
    local_id                 TEXT PRIMARY KEY REFERENCES documents(local_id) ON DELETE CASCADE,
    title                    TEXT,
    head                     TEXT,
    remote_head              TEXT,
    dirty                    INTEGER NOT NULL DEFAULT 0 CHECK (dirty IN (0, 1)),
    sync_status              TEXT NOT NULL DEFAULT 'unknown',
    sync_error               TEXT,
    unresolved_comment_count INTEGER,          -- NULL until hydrated
    pending_suggestion_count INTEGER,          -- NULL until hydrated
    comments_digest          TEXT,             -- cached compute_comments_digest for Cold sweeps
    head_mtime_ns            INTEGER,          -- skip re-reading unchanged stores on restart
    comments_mtime_ns        INTEGER,
    hydrated_at              TEXT
);
```

#### Schema v3 (Phase 3: cross-document activity inbox, ships with `local-daemon` Phase 3)

Backs `recentActivity(limit, unresolvedOnly)` without scanning every document's `comments.jsonl` per query. Read markers live in a separate table so wiping and rebuilding `activity_items` never clears what the user has already read.

```sql
CREATE TABLE activity_items (
    local_id    TEXT NOT NULL REFERENCES documents(local_id) ON DELETE CASCADE,
    item_kind   TEXT NOT NULL CHECK (item_kind IN ('comment', 'suggestion', 'revision')),
    item_id     TEXT NOT NULL,
    author      TEXT,
    snippet     TEXT,
    status      TEXT,
    occurred_at TEXT NOT NULL,
    is_staged   INTEGER NOT NULL DEFAULT 0 CHECK (is_staged IN (0, 1)),
    PRIMARY KEY (local_id, item_kind, item_id)
);

CREATE INDEX idx_activity_recent     ON activity_items(occurred_at DESC);
CREATE INDEX idx_activity_unresolved ON activity_items(occurred_at DESC)
    WHERE status IN ('open', 'pending');

CREATE TABLE activity_reads (
    local_id  TEXT NOT NULL REFERENCES documents(local_id) ON DELETE CASCADE,
    item_kind TEXT NOT NULL CHECK (item_kind IN ('comment', 'suggestion', 'revision')),
    item_id   TEXT NOT NULL,
    read_at   TEXT NOT NULL,
    PRIMARY KEY (local_id, item_kind, item_id)
);
```

### One-time migration from `index.jsonl`

When `StateDb::open()` runs the v1 migration on a fresh `state.db` and `<state_dir>/index.jsonl` exists:

1. Read and parse `<state_dir>/index.jsonl` with the existing last-record-wins parser (`parse_index`).
2. Canonicalize each path with `index::canonicalize_index_path()`, which resolves only the parent directory so a symlinked `.md` keeps its own store. Where several entries canonicalize to the same path, keep the one with the latest `last_seen` and fill in any `local_id`, `doc_id`, or `remote_url` it lacks from the others.
3. Keep each entry's existing `local_id` so `/d/<local_id>` links, bookmarks, and open tabs still work. Generate a random 12-character base62 `local_id` only for entries that have none, checking it against the IDs already in use. Insert all rows inside the same `BEGIN IMMEDIATE` transaction that sets `user_version = 1`.
4. Rename `<state_dir>/index.jsonl` to `<state_dir>/index.jsonl.migrated` after the transaction commits so a second process never re-imports it and the original file stays recoverable if the user downgrades. If the rename fails on a concurrent race (`NotFound`), ignore it.

## Alternatives and trade-offs

| Alternative | Trade-off | Why not chosen |
|---|---|---|
| **Keep `index.jsonl` append-only with `index.lock`** | Zero new dependencies and plain-text inspection. | Breaks on relocate when keyed by `path`; switching to `local_id` requires tombstones, compaction, and manual secondary-index scans, and still leaves Phase 2 and Phase 3 caches without a home. |
| **Lock-held atomic rewrite of `index.json`** | Zero new dependencies, fixes unbounded growth, and simplifies relocate and forget for small document counts. | Every write rewrites the whole file under an exclusive lock, splits pins or caches across separate files, and still needs migration once Phase 2 and Phase 3 caches arrive. |
| **Pure-Rust KV store (`redb`, `fjall`)** | No C code in the build. | Both hold an exclusive file lock while open, so CLI commands cannot open the database while the daemon is running. Requires a dual HTTP-IPC and direct-open path plus hand-rolled secondary indexes. |
| **LMDB (`heed`)** | Supports multi-process concurrent reads. | Also a C dependency, carries fixed `map_size` resizing quirks across platforms, and lacks SQL constraints and secondary indexes. |
| **Turso / `limbo` (pure-Rust SQLite rewrite)** | Pure Rust with SQLite SQL. | Multi-process WAL locking and edge-case stability are still maturing; not worth risking user local state while bundled SQLite is mature. |
| **`sqlx` instead of `rusqlite`** | Native async API and compile-time query checking. | Larger dependency tree and build overhead than `rusqlite`. `verso-cli` is mostly synchronous commands, and `spawn_blocking` is straightforward inside the daemon. |

**Note on C build dependencies:** `docs/dev/plans/cli-search/cli-search.md` initially rejected SQLite FTS5 in part to avoid a C compiler requirement in `cargo install`. As of 2026-12-18, `crates/verso-cli/Cargo.toml` already builds C and assembly through `ring` and `zstd` (`zstd-sys`) using a plain `cc` toolchain (while avoiding `aws-lc-rs`, which requires CMake). Bundled `rusqlite` compiles a single `sqlite3.c` amalgamation with the same `cc` toolchain and no CMake. `cli-search.md` still chooses Tantivy over SQLite FTS5 for edit-distance fuzzy search and BM25 snippet ranking.

## Phased implementation plan

### Phase 1: Migrate `index.rs` to `state.db` (standalone prerequisite PR)

Ships independently before `local-daemon` Phase 1 and `cli-search` Phase 1.

- **Dependencies:** Add `rusqlite = { version = "0.32", features = ["bundled"] }` (or latest compatible release at implementation time) and `rand` (if not already direct in `verso-cli`) to `crates/verso-cli/Cargo.toml`. Requires an independent review under the `CLAUDE.md` dependency review gate.
- **Shared `state_dir()` helper:** Respect `VERSO_HOME` when set and non-empty, falling back to `~/.verso/`. Switch `user_config_path()` in `crates/verso-cli/src/cli.rs` and the new database module to use it.
- **New `crates/verso-cli/src/state_db.rs`:**
  - `StateDb::open()` with WAL pragmas, `0700`/`0600` permissions on Unix, `user_version = 1` migration, and one-time `index.jsonl` import.
  - Methods: `upsert`, `upsert_batch`, `list_recent`, `list_active_paths`, `find_by_doc_id`, `find_by_local_id`, `relocate`, `forget`, `set_pinned`, `set_excluded`, `set_archived`.
- **Replace callers of `index.rs`:** Update `verso recent`, `verso pull`, `verso new`, `verso commit`, `verso comment`, `verso suggest`, and `verso share` to call `state_db`, keeping `parse_index` as a migration helper.
- **Verification:**
  - Unit and integration tests under temporary `VERSO_HOME` directories: v1 schema creation, idempotent `upsert` preserving `local_id` and remote metadata, symlink and `..` path canonicalization, `relocate` preserving `local_id`, `forget` removing the row, `find_by_doc_id` returning the most recent `last_seen`, one-time `index.jsonl` import (including preserved `local_id` values, entries without one, malformed lines, and duplicate canonical paths), and concurrent multi-process writes verifying `busy_timeout` under WAL.
  - Measure `target/release/verso` binary size and clean build time before and after adding bundled `rusqlite` (expected estimate: ~1 to 2 MB on the 43 MB release binary as of 2026-12-17; record the measured delta in the PR description).

### Phase 2 and Phase 3 (carried by `local-daemon`)

- **`local-daemon` Phase 2a:** Bump `user_version` to `2`, add `document_summaries`, populate it during eager and progressive hydration, and add a `verso daemon rebuild-cache` (or `--reset-cache`) path that clears derived tables without touching `documents`.
- **`local-daemon` Phase 3:** Bump `user_version` to `3`, add `activity_items` and `activity_reads`, and wire `recentActivity` and inbox read markers to them.

## Risks and open questions

### Risks

- **SQLite `-wal` and `-shm` files on network home directories:** WAL mode relies on POSIX shared memory (`-shm`) and can fail on some NFS mounts. If opening in WAL mode returns `SQLITE_PROTOCOL` or `SQLITE_IOERR`, fall back to `journal_mode = DELETE` with a warning to stderr.
- **Downgrading `verso` after migration:** An older `verso` binary still reads `index.jsonl` and ignores `state.db`. Leaving the renamed `index.jsonl.migrated` file on disk lets a user recover their pre-migration index if they ever downgrade.

### Open questions

1. **Pins in `state.db` versus `config.toml`:** Storing `pinned` in `documents` avoids rewriting human-edited `config.toml` from the daemon UI, at the cost of pins not being plain-text editable in `config.toml`. Confirm that `state.db` is the sole owner of pins (removing `[daemon] pinned` from `local-daemon.md`).
2. **Staged remote annotations while dirty:** `local-daemon.md` holds unmerged remote annotations in daemon memory while a working copy is dirty. Confirm whether Phase 3 should mirror only summary rows (`is_staged = 1`) into `activity_items` while keeping full unmerged annotation payloads in memory.
3. **Post-migration handling of `index.jsonl`:** Renaming `index.jsonl` to `index.jsonl.migrated` prevents accidental double-imports and preserves a backup. Confirm that rename is preferred over deleting `index.jsonl` or keeping a marker table in `state.db`.
