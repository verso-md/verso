# Design: local CLI search (`verso search`)

**Status:** draft, 2026-12-21. **Owner:** Stephen Spalding. **Decisions:** `tantivy` approved (estimated 7% to 12% bump on the 43 MB release binary, to be measured in Phase 1), HTTP embedders in Phase 2 before built-in Model2Vec in Phase 3, and the local document index exposed by `crates/verso-cli/src/index.rs` (`<state_dir>/index.jsonl`) as the sole default document source.

**Update, 2026-12-22:** the document index is now the SQLite database `<state_dir>/state.db`, not `index.jsonl`. Read `index.jsonl` below as that index, through the functions in `crates/verso-cli/src/index.rs`. The default scope leaves out archived documents.

## Summary

Add `verso search` to `verso-cli` using a disposable local cache in `<state_dir>/search/` (default `~/.verso/search/`): Tantivy for fuzzy full-text search and a flat section-level vector store fused via Reciprocal Rank Fusion. Cost: adding `tantivy` to `verso-cli`, incremental index sync, and embedding provider config.

## Why `index.jsonl` and grep fall short

As of 2026-12-21, `crates/verso-cli/src/index.rs` records every touched document in `<state_dir>/index.jsonl` (`path`, `slug`, `last_seen`, `local_id`, `doc_id`, `remote_url`). That index powers `verso recent`, URL lookup during `verso pull`, and document hydration and `local_id` allocation in `crates/verso-cli/src/daemon.rs`, but it stores metadata only and cannot search document contents.

Once a user accumulates dozens or hundreds of verso documents across project folders and `~/verso/`, finding a document by its contents requires knowing which directory it lives in and running `rg` or `grep`. Plain substring search misses typos, ignores Markdown structure (titles and headings carry the same weight as footnotes), cannot rank results by relevance, and fails on conceptual queries where the exact word never appears in the text.

Hosted search on `vso.pub` solves a different problem (multi-tenant server scale and shared documents) and can use a different backend. Local-first authoring needs fast search over local working copies with zero server dependency.

## Goals and non-goals

### Goals

- Return ranked, typo-tolerant full-text matches with highlighted snippets, heading breadcrumbs, and line numbers from `verso search <query>` with zero configuration.
- Support hybrid lexical + semantic retrieval via Reciprocal Rank Fusion (RRF) when an embedding provider is available, degrading cleanly to lexical-only search when offline or unconfigured.
- Keep `<state_dir>/search/` strictly disposable and separate from `.verso.<stem>/` stores so document portability and git working trees are untouched.
- Keep the search stack pure Rust with no C++ or native ML runtime dependencies (no ONNX Runtime or `sqlite-vec` extension), preserving clean `cargo install` and cross-platform `install.sh` builds.
- Emit structured output via `--json` for scripts, `fzf`, and coding agents, matching `verso validate --json`.
- Share the search module cleanly so the local daemon (`crates/verso-cli/src/daemon.rs`) can expose a GraphQL `search` query and keep the index warm without duplicating logic.

### Non-goals

- Replacing `vso.pub` server search.
- Searching arbitrary non-verso Markdown files across the whole filesystem by default.
- Storing search indexes inside `.verso.<stem>/` or syncing index files over the wire.
- Searching full revision history in v1 (working copies only; comment search is an explicit flag in a later phase).

## Architecture

### Command surface

```
verso search <query> [options]
```

| Flag | Behavior |
|---|---|
| `<query>` | Free-text search query. Supports quoted phrases (`"token refresh"`). Optional when `--reindex` or `--status` is passed (`required_unless_present_any = ["reindex", "status"]`). |
| `--dir <path>` | Restrict search to verso documents under `<path>` (ad-hoc discovery if not yet in `index.jsonl`). |
| `--limit <n>` | Maximum number of matching documents to return (default: `10`). |
| `--mode <hybrid\|lexical\|semantic>` | Retrieval mode. Defaults to `hybrid` when an embedding provider is active, otherwise `lexical`. Passing `--mode semantic` when no provider is configured (including all of Phase 1) exits with code `2`. |
| `--fuzzy <0\|1\|2>` | Maximum Levenshtein edit distance for unquoted terms of length >= 4 (default: `1`; `0` disables fuzzy matching). Applies only to terms with no exact match in scope. Terms shorter than 4 chars always use edit distance `0` to avoid noisy matches on 2- to 3-char words. |
| `--comments` | Include `.verso.<stem>/comments.jsonl` text (Phase 3). |
| `--json` | Emit a JSON array of results to stdout. |
| `--reindex` | Rebuild the manifest and lexical index in place and embed all pending sections (reusing cached vectors whose `(embedder_key, section_hash)` still match) before querying, or stand alone with no `<query>` to warm the cache. |
| `--status` | Print index stats (indexed docs, sections, cache size, active embedding provider, stale count) and exit. Can't be combined with a query, `--reindex` or `--json`. |

**Exit codes (aligned with `spec/verso-cli.md` §5):** `0` on success (including zero matches, matching `verso recent`), `1` on runtime/index errors, `2` on invalid CLI arguments or invalid config, `4` on embedder network/unreachable errors under explicit `--mode semantic`, `5` on embedder authentication errors (`401`/`403`) under explicit `--mode semantic`.

**Human output format:**

```
1. Local verso daemon (docs/dev/plans/local-daemon/local-daemon.md)
   Architecture > Command surface and lifecycle  (line 43)
   ...starts the shared background **daemon** on 127.0.0.1:3773 if needed...

2. Auth design (~/verso/auth-design.md)
   Token refresh  (line 88)
   ...rotates the session **token** only on explicit restart...
```

When stdout is not a TTY, or when `VERSO_NO_COLOR` or `NO_COLOR` is set (`spec/verso-cli.md` §7), ANSI highlight codes are omitted. The displayed line number (for example, `(line 43)`) is computed from the matched span inside the newline-aligned section body (`line_start + newlines_before_match`), falling back to `line_start` for title/heading/path-only or semantic-only matches.

**JSON output format (`--json`):** `match_kind` is one of `"lexical"`, `"semantic"`, or `"hybrid"`.

```json
[
  {
    "path": "/abs/path/to/local-daemon.md",
    "slug": "local-daemon",
    "title": "Design: local verso daemon",
    "doc_id": "abc123",
    "score": 0.0321,
    "match_kind": "hybrid",
    "sections": [
      {
        "heading": "Architecture > Command surface and lifecycle",
        "heading_slug": "command-surface-and-lifecycle",
        "line_start": 41,
        "line_end": 73,
        "snippet": "...starts the shared background daemon on 127.0.0.1:3773..."
      }
    ]
  }
]
```

### Document discovery and freshness

By default, `verso search` discovers candidate documents solely from live paths returned by `crates/verso-cli/src/index.rs` (`<state_dir>/index.jsonl`, skipping paths that no longer exist on disk, matching `verso recent`). Any future directory-registration feature or backing-store migration behind `index.rs` flows through that same API, so search inherits it transparently.

**Path canonicalization:** `crates/verso-cli/src/index.rs` already provides `canonicalize_index_path()`, which canonicalizes the parent directory on upsert while intentionally preserving the final filename so symlinked working copies (`demo.md -> source.md` paired with `.verso.demo/`) keep their store identity, and `parse_index()` deduplicates legacy `..` spellings. `verso search` exposes and reuses `index::canonicalize_index_path()` (rather than calling `std::fs::canonicalize()` on the `.md` file itself) and deduplicates candidate paths before syncing or querying so `--dir` walks and `index.jsonl` entries produce identical keys.

If `<state_dir>/index.jsonl` is missing, unreadable, or contains zero existing documents (and `--dir` was not passed), `verso search` returns zero matches and prints a short hint to stderr (for example, `No indexed verso documents. Open or commit a document first, or pass --dir <path>.`) so cloned or hand-copied documents do not silently return empty output.

Only the `.md` working copy is indexed, including uncommitted edits. If a `.verso.<stem>/` store exists without a `<stem>.md` working copy on disk, it is skipped without error (and pruned from the cache if it was previously indexed).

When `--dir <path>` is passed, `verso search` canonicalizes `<path>` with `std::fs::canonicalize()` (so directory aliases like `docs/../docs` match), walks it for `.verso.<stem>/` stores (reusing the workspace discovery rules in `crates/verso-cli/src/serve.rs`, skipping `.git`, `node_modules`, `target`, but visiting each directory once however many symlinks lead to it), normalizes each discovered file path via `index::canonicalize_index_path()`, and restricts queries to that document set without adding them to `index.jsonl`. Because `--dir` documents remain cached in `<state_dir>/search/` for fast repeated `--dir` runs, both default and `--dir` queries enforce the active path set inside the query itself (never post-filtering after top-K), so ad-hoc `--dir` documents never leak into or crowd out default search results.

**Lazy incremental sync:** On every `verso search`, the CLI reads a lightweight manifest (`<state_dir>/search/v<N>/manifest.json`) mapping normalized `path` to `{ mtime_secs, mtime_nanos, byte_len, content_hash, sections: [section_hash...] }`.

- **Fast skip:** If `(mtime, byte_len)` matches the manifest, the file is skipped with a single `stat()` call.
- **Content-hash skip:** If `(mtime, byte_len)` differs (for example, after `git checkout` or `touch`), the file is read and hashed with SHA256. If `content_hash` matches the manifest, only `(mtime, byte_len)` is updated and re-chunking/re-indexing is skipped.
- **Update:** If `content_hash` changed or the path is new, the file is chunked into sections, its old Tantivy entries (header and section records) are deleted by `path_exact` and replaced, and only sections whose `section_hash` is absent from the vector cache are sent to the embedding provider.
- **Pruning:** Pruning checks only whether previously indexed paths still exist on disk (`!path.exists()`). Running `verso search --dir <subdir>` never prunes cached entries outside `<subdir>`; it only restricts the query scope to `<subdir>`.
- **Crash consistency and in-place `--reindex`:** Under `search.lock`, writes inside `<state_dir>/search/v<N>/` happen in a fixed order: (1) commit Tantivy (`IndexWriter::commit()`), (2) append new vectors to the active `vectors.<gen>.bin` (or write a new compacted `vectors.<gen+1>.bin`) and atomically replace `vectors.idx` (write temp file in `<state_dir>/search/v<N>/`, then rename), and (3) atomically replace `manifest.json` (write temp file, then rename). If a crash occurs before `manifest.json` is renamed, the next run re-syncs those files idempotently instead of marking stale content fresh. `--reindex` rebuilds the Tantivy index in place via `IndexWriter::delete_all_documents()`, re-adding all active records, and committing atomically, while reusing valid `(embedder_key, section_hash)` entries in the vector cache so unchanged sections are never re-embedded; it never deletes the active directory out from under concurrent readers.

When nothing has changed, sync over a few hundred documents takes a few milliseconds.

### Cache layout, state directory, and concurrency

`crates/verso-cli/src/home.rs` already resolves the user-level state directory via `home::verso_home_dir()` (honoring non-empty `VERSO_HOME`, defaulting to `~/.verso/`, and isolating unit tests in a per-process temp directory), and `index.rs`, `cli.rs`, and `daemon.rs` already use it. Phase 1 reuses `home::verso_home_dir()` and adds a `home::search_dir()` helper returning `<state_dir>/search/`.

All search state lives under `<state_dir>/search/`, with the advisory lock permanently at the top level and versioned data in `v<SCHEMA_VERSION>/`:

```
<state_dir>/search/
  search.lock          # permanent advisory lock (std::fs::File::try_lock); never deleted
  v<N>/                # versioned data directory for schema version N
    manifest.json      # per-document mtime, byte length, content hash, section hashes
    lexical/           # Tantivy index directory
    vectors.<gen>.bin  # packed f16 vectors for generation <gen>, keyed by (embedder_key, section_hash)
    vectors.idx        # active generation + offset table (single atomic commit point)
```

Keeping `search.lock` outside `v<N>/` ensures `search.lock` is never unlinked (preventing Unix dual-writer races across unlinked inodes). On a schema version bump, the CLI creates and writes to `v<N+1>/` and cleans up old `v<old>/` directories under `search.lock` (ignoring busy-file deletion errors on Windows and retrying on later syncs). On corruption inside `v<N>/`, only `v<N>/` is deleted and recreated under `search.lock`, leaving `search.lock` untouched.

**Blocking I/O, locking, and async runtime:** `crates/verso-cli/src/main.rs` runs under `#[tokio::main]`, whereas Tantivy and `std::fs::File::try_lock` are blocking. All lock acquisition, manifest/file sync, and Tantivy index/query calls run inside `tokio::task::spawn_blocking`, keeping async `Embedder::embed_batch` HTTP calls off the blocking pool and ensuring safe reuse later inside the async local daemon. Sync uses `File::try_lock()` on `<state_dir>/search/search.lock`: if another process already holds the lock (for example, during a long `--reindex`), `verso search` skips sync and queries the last committed snapshot immediately (Tantivy readers require no lock), printing a one-line note to stderr. If no committed snapshot exists yet (first-ever build in progress), it prints `note: search index is being built by another process; retry shortly` to stderr instead of returning silent empty results.

### Markdown section chunking

Each `.md` working copy is parsed with `pulldown-cmark` using `verso_core::slug::reader_options()` (the same options used by the reader view and `verso validate`) into heading-bounded sections:

- **Front matter:** `reader_options()` parses YAML (`---`) and TOML (`+++`) front matter as metadata blocks; front matter is excluded from indexed body text in v1.
- **Document title:** the first level-1 heading (`# ...`), falling back to the filename slug.
- **Section boundaries:** every Markdown heading (`#` through `######`) starts a new section. Content before the first heading forms a root section with an empty heading breadcrumb. Raw HTML headings (`<h2>...</h2>`) do not start new sections in v1, but they still participate in anchor-ID numbering via `heading_ids()` below.
- **Heading breadcrumb and anchor:** active heading stack joined with ` > ` (for example, `Architecture > Cache layout, state directory, and concurrency`). Compute anchor IDs by calling `verso_core::slug::heading_ids(markdown)` once per document and looking up each Markdown heading's start byte offset in that list, so duplicate `-1`/`-2` suffixes, explicit HTML `id`s, raw HTML headings, and image alt text handling stay identical to the SPA renderer and `verso validate`.
- **Newline-aligned plain text (`body`):** Markdown inline syntax is stripped to plain text while preserving code identifiers, link text, and list items (code fences are retained; cap section body at 4,000 bytes per chunk and split oversized sections on paragraph boundaries with the same heading breadcrumb). While walking `pulldown-cmark`'s `into_offset_iter()`, emit `\n` transitions matching the exact 1-based source line of each text/code event so line `i` of stored `body` maps 1-to-1 to source line `line_start + i` (syntax-only lines such as fence delimiters become empty lines ignored by Tantivy's tokenizer).
- **Line numbers:** `pulldown-cmark`'s byte-offset iterator (`into_offset_iter()`) maps each section start and end byte offset to 1-based `line_start` and `line_end`. Any byte offset `pos` inside stored `body` maps back to its exact 1-based source line via `line_start + body[..pos].bytes().filter(|&b| b == b'\n').count()`.
- **Section hash:** `sha256(title + "\n" + heading_breadcrumb + "\n" + normalized_plain_text)` using `sha2` (already in `verso-cli`).

Indexing at section granularity solves two problems at once: embeddings stay focused on one topic instead of averaging an entire 20-page document, and editing a section body invalidates only that section's hash (shifting later section positions does not invalidate unchanged vectors). Because `title` is included in `section_hash` to give every section document-level context, editing the document's H1 title intentionally invalidates and re-embeds all sections in that document.

### Lexical index (Tantivy)

Each document writes one document-header record (`record_kind = "doc"`) holding its document-level fields (`title`, `slug`, `path_text`, plus a preview snippet of section 0) and one section record (`record_kind = "section"`) per heading section holding `heading` and `body`. Keeping `title`, `slug`, and `path_text` on a single header record rather than repeating them across every section prevents a title match on a long document (such as `spec/verso-spec.md` with ~175 headings) from flooding the section hit list.

| Field | Indexed | Stored | Boost | Present on | Notes |
|---|---|---|---|---|---|
| `record_kind` | STRING | yes | - | `doc`, `section` | `"doc"` or `"section"` |
| `path_exact` | STRING, fast | yes | - | `doc`, `section` | Exact normalized path for delete-by-path and scope filtering |
| `path_text` | TEXT | no | 1.0 | `doc` | Tokenized path for matching directory/file names |
| `slug` | TEXT | yes | 2.5 | `doc` | Filename stem |
| `title` | TEXT | yes | 3.0 | `doc` | Document H1 |
| `heading` | TEXT | yes | 2.0 | `section` | Heading breadcrumb |
| `body` | TEXT | yes | 1.0 | `section` (stored preview on `doc`) | Newline-aligned plain-text section body |
| `line_start` | u64 | yes | - | `doc`, `section` | 1-based start line (`1` on `doc`) |
| `line_end` | u64 | yes | - | `doc`, `section` | 1-based end line |
| `heading_slug` | STRING | yes | - | `section` | Anchor ID from `verso_core::slug::heading_ids()` |

On document update or removal, all Tantivy records (`doc` and `section`) matching `path_exact` are deleted and the document's current records are re-added.

**Query construction and ranking:**
- Use Tantivy's standard lowercasing/alphanumeric tokenizer without stopword removal so short technical terms and phrases remain searchable.
- Parse quoted segments (`"token refresh"`) as `PhraseQuery` clauses with no fuzzy expansion. A query consisting solely of quoted phrases runs purely as phrase queries.
- Build a nested `text_query` (`BooleanQuery` of `SHOULD` clauses across `title`, `slug`, `heading`, `body`, and `path_text` with their field boosts, requiring at least one text clause to match), and combine it with the active scope filter in an outer `BooleanQuery` as `MUST(text_query) AND MUST(TermSetQuery(path_exact, active_scope))`. Never place `SHOULD` text clauses as siblings of `MUST(scope)`, because Tantivy drops `minimum_number_should_match` to `0` when any `MUST` sibling is present and a nonsense query would match every in-scope document.
- **Typo tolerance per term:** a term with an exact match in any field of any document in scope is matched exactly. An unquoted term of length >= 4 with none is matched with `FuzzyTermQuery` (`distance = fuzzy`, `transposition_cost_one = true`). With `--fuzzy 0`, or when no term is misspelled (or the misspelled ones resemble nothing), the ranking is plain BM25 with field boosts.
- **Ranking with a typo:** Tantivy's `FuzzyTermQuery` scores via `ConstScorer` (flat boost, no BM25/IDF), so by score alone a fuzzy `title` hit (3.0) could outrank an exact `body` hit on a common word. Documents are therefore ordered by, in turn:
  1. how many of the query's terms and phrases they match, exactly or fuzzily, leaving out common words;
  2. how many of those they match exactly;
  3. how many they match, common words included;
  4. the score, in which common words weigh 1%.

  The sections of a document are ordered the same way, where a word can also be common among the sections of that document.

  A *common* word is one matched exactly in more than half of the documents in scope and in more of them than any misspelled term is. So `the daemn` ranks documents with "daemon" above those with only "the", while `zebra daemn` ranks an exact match for a rare "zebra" above a fuzzy one for "daemon". The terms are counted per document, not per record, using `path_exact` as a fast field.
- **Candidate depth and paging:** Set `K = max(50, limit)`. Page Tantivy hits (`TopDocs::with_limit(batch).and_offset(offset)`) until `K` distinct `path_exact` values are collected or matching records are exhausted, keeping the highest-scoring section per document (and up to 2 runner-up sections in `--json` mode).
- **Snippet and line-number extraction:** Because Tantivy's `FuzzyTermQuery` does not override `Query::query_terms()`, `SnippetGenerator::create` drops fuzzy-only terms (df = 0) and yields empty snippets for typo queries. Instead, extract snippets directly from the stored newline-aligned `body` by tokenizing with the same lowercasing/alphanumeric rule, locating exact phrase/term matches, and fuzzy token matches via `strsim::osa_distance` (already in `crates/verso-cli/Cargo.toml`) for misspelled terms, computing the exact 1-based match line (`line_start + newlines_before_match`), selecting a ~160-char window around the highest-density match (preferring exact over fuzzy spans, and both over common words), collapsing newlines/whitespace for display, and highlighting matched spans. When a document matched only on its `doc` record (`title`, `slug`, `path_text`) or `heading` with no match in `body`, emit the first ~160 chars of `body` (unhighlighted) and report `line_start`.

### Semantic index and hybrid ranking

**Vector storage:**
- Store L2-normalized vectors as `f16` (2 bytes per dimension) in generation-numbered files `vectors.<gen>.bin`, referenced by `vectors.idx` (which records the active `<gen>`, `embedder_key`, dimension, and `section_hash -> slot` offsets). `embedder_key` is a composite of `(provider, normalized_url, model)` (for example, `ollama|http://localhost:11434|nomic-embed-text`), so switching provider or endpoint under the same model name never reuses incompatible vectors.
- Pruning unreferenced hashes removes entries from `vectors.idx`, leaving dead slots in `vectors.<gen>.bin`. During `--reindex` or whenever dead slots exceed 50%, compaction writes live vectors to a new `vectors.<gen+1>.bin` and atomically renames `vectors.idx` as the single commit point, so concurrent readers and crashes never observe mismatched offsets. Unreferenced older `vectors.<old>.bin` files are deleted on the next locked sync (ignoring deletion errors, such as an open file on Windows, and retrying on later syncs); if a lockless reader gets `NotFound` opening `vectors.<gen>.bin` after reading `vectors.idx`, it re-reads `vectors.idx` once and retries.
- Example footprint (assumption: 384-dim embeddings, 2,000 local documents averaging 10 sections each = 20,000 sections): `20,000 * 384 * 2` bytes = ~15 MB on disk.
- Query time: normalize the query vector and compute exact dot product against all active sections for the current `embedder_key`. Over 20,000 x 384 vectors in Rust, a tight loop completes in a few milliseconds with 100% recall and no approximate-index tuning.
- If the configured `embedder_key` or vector dimension changes, a new empty `vectors.<gen+1>.bin` and `vectors.idx` are committed for the new configuration while keeping the Tantivy lexical index intact.

**Hybrid fusion (Reciprocal Rank Fusion):**
- Retrieve up to `K = max(50, limit)` distinct documents from the lexical query (ranked `1..=K`, paged from matching records as above) and up to `K` distinct documents from the vector query (ranked `1..=K`, filtered to the active path scope and taking each document's best-scoring section).
- Combine scores with standard RRF (`k = 60`):

  ```
  rrf_score(doc) = 1.0 / (60.0 + rank_lex) + 1.0 / (60.0 + rank_vec)
  ```

- If a document appears in only one list, only that term contributes. RRF avoids calibrating BM25 scores against cosine similarities and rewards documents that match both lexically and semantically.

### Embedding providers

Configured in `<state_dir>/config.toml` under `[search.embeddings]` (all optional; missing section means lexical-only search unless a built-in local model is chosen as default):

```toml
[search.embeddings]
# "none" | "ollama" | "openai" | "model2vec"
provider = "ollama"
model = "nomic-embed-text"
url = "http://localhost:11434"
# For OpenAI-compatible APIs (OpenAI, Gemini OpenAI-compat, Voyage, llama.cpp):
# Note: remote endpoints send document section text to that third-party API.
# provider = "openai"
# model = "text-embedding-3-small"
# url = "https://api.openai.com/v1"
# api_key_env = "OPENAI_API_KEY"
```

Provider implementations behind a small `Embedder` trait:

```rust
enum EmbedInputKind {
    Query,
    Document,
}

trait Embedder {
    /// Composite cache key: (provider, normalized_url, model).
    fn embedder_key(&self) -> &str;
    async fn embed_batch(&self, kind: EmbedInputKind, texts: &[String]) -> Result<Vec<Vec<f32>>>;
}
```

Passing `EmbedInputKind` lets asymmetric models such as `nomic-embed-text` apply their required `search_query:` and `search_document:` prefixes cleanly.

1. **Ollama (`provider = "ollama"`):** POST `<url>/api/embed` using the existing `reqwest` client. Local, private, zero binary bloat.
2. **OpenAI-compatible HTTP (`provider = "openai"`):** POST `<url>/embeddings` with Bearer token read from `api_key_env` (never stored in plaintext in `config.toml` unless the user explicitly sets it, and `api_key_env` is the documented path). Covers OpenAI, Gemini, Voyage, and local `llama-server`. Remote endpoints transmit document section text off-machine.
3. **Built-in Model2Vec (`provider = "model2vec"`, Phase 3):** Pure-Rust static token-embedding lookup + mean pooling over a small quantized model (such as `potion-base-8M`, ~15 MB downloaded on first use to `<state_dir>/models/`). Runs in sub-millisecond time per chunk on CPU with no transformer runtime, no ONNX Runtime, and no C++ dependencies. In Phase 2, `provider = "model2vec"` is rejected with a clear config error until Phase 3 ships.

**Inline embedding cap and failure handling:**
- During a normal `verso search`, if more than `200` unembedded sections need embedding (for example, on a first-time semantic build over a large library), `verso search` skips embedding new sections for that invocation, runs hybrid search over any sections that already have vectors (or lexical-only if none exist yet), and prints a note to stderr (`note: <M> sections need embeddings; run \`verso search --reindex\` to build the semantic index`). Small incremental edits (`<= 200` sections) embed inline; `--reindex` embeds all pending sections with progress output to stderr while reusing cached vectors.
- Under `--mode hybrid` (default when a provider is configured), if the embedding provider is unreachable or returns an authentication error, `verso search` logs a one-line warning to stderr (`warning: embedding provider unavailable, falling back to lexical search`) and returns lexical results with exit code `0`.
- Under explicit `--mode semantic`, provider failures do not fall back to lexical search: unreachable/network errors exit with code `4` and authentication errors (`401`/`403`) exit with code `5`, matching `spec/verso-cli.md` §5.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| **SQLite FTS5 + `sqlite-vec`** | Bundles C SQLite and a native `sqlite-vec` extension, adding C build dependencies to `verso-cli`. FTS5 also lacks true edit-distance fuzzy search without extra trigram and rerank layers, whereas a flat `f16` dot-product loop already handles local exact vector search in milliseconds. |
| **`fastembed-rs` / ONNX Runtime (`ort`)** | Best out-of-the-box local transformer quality, but depends on C++ `libonnxruntime` shared libraries that complicate `cargo install` and cross-platform prebuilt releases. Worth revisiting only as an opt-in Cargo feature if Model2Vec quality proves insufficient. |
| **Scan files on every query with `strsim` / `nucleo-matcher` (no persistent index)** | Zero index management and tiny binary footprint, but reads and parses every `.md` file on every query and lacks BM25 IDF weighting, phrase queries, and snippet generation. Performance degrades noticeably past a few hundred large documents. |
| **Embedded vector DB (`lancedb` / `qdrant`)** | Heavy dependency graph and disk overhead for a workload of <50,000 local sections where exact dot-product search already runs in milliseconds. |

## Phased implementation plan

### Phase 1: Lexical fuzzy search (`verso search`)

Deliver immediate zero-config value with no embedding setup required.

- **Dependencies:** Add `tantivy` to `crates/verso-cli/Cargo.toml` (requires independent review per `CLAUDE.md` review gate for dependency manifests).
- **Reuse existing `home.rs` and `index.rs` helpers:** Add `home::search_dir()` on top of `home::verso_home_dir()` (which already handles `VERSO_HOME` and unit-test temp-dir isolation) and expose `index::canonicalize_index_path()` as `pub(crate)` so search normalizes file paths identically to `index.rs` while preserving symlinked working-copy stems.
- **New modules under `crates/verso-cli/src/search/`:**
  - `mod.rs`: `SearchOptions`, `SearchResult`, `SectionHit`, cache directory resolution (`home::search_dir()` with permanent top-level `search.lock` and versioned `v<N>/` data subdir), `spawn_blocking` entry points.
  - `chunker.rs`: `pulldown-cmark` heading-section splitter using `verso_core::slug::reader_options()` and `verso_core::slug::heading_ids()`, newline-aligned plain text `body`, byte-to-line mapping, `sha256` section hashes.
  - `manifest.rs`: `(path, mtime, byte_len, content_hash, section_hashes)` two-stage diffing and persistence inside `v<N>/`.
  - `lexical.rs`: Tantivy schema with separate `doc` header and `section` records (`path_exact` + `path_text`, no `section_key`), incremental delete-by-path/add/commit, nested `MUST(text_query) AND MUST(TermSetQuery(path_exact))` query builder, per-term typo tolerance, paged `K = max(50, limit)` deduplication, custom typo-aware snippet extractor (`strsim::osa_distance`) with newline-aligned match line computation and title/path-only fallback.
- **CLI wiring and docs:** Add `Command::Search` in `crates/verso-cli/src/cli.rs` with `--dir`, `--limit`, `--mode` (`--mode semantic` exits with code `2` in Phase 1), `--fuzzy`, `--json`, `--reindex`, `--status`, `VERSO_NO_COLOR`/`NO_COLOR` handling, and add a `verso search` entry to `spec/verso-cli.md`.
- **Verification:**
  - Unit tests for chunker (duplicate heading slugs and raw HTML headings via `heading_ids()`, nested breadcrumbs, YAML/TOML front matter exclusion, code fences, Unicode byte offsets, newline-aligned source line numbers with links/emphasis/fences before a match, oversized section splitting).
  - Unit tests for lexical index: nonsense/no-match query returns 0 hits even with in-scope docs, typo query (`daemn` -> `daemon`) produces a highlighted snippet and exact match line, title/path-only match falls back to section-0 preview at line 1, exact-body outranks fuzzy-title, long document (~175 sections) title match does not crowd out other docs, `--limit > 50` returns >50 docs.
  - Integration tests using temporary `VERSO_HOME` directories: `canonicalize_index_path` deduping (`..` segments, parent symlinks, and preserving final symlinked `.md` filenames), fuzzy typo matching, phrase-only queries, short-term queries, title > heading > body ranking, mtime-changed/content-unchanged skip, incremental re-index after file edit, missing-working-copy skip, `--dir` scoping without pruning out-of-subtree cache entries and without leaking `--dir` docs into default queries, `try_lock` snapshot fallback during concurrent `--reindex` (and first-run lock-held note), empty-index hint, and `--json` schema.
  - Acceptance check: measure `target/release/verso` size with `cargo build --release` before and after adding `tantivy`, and run `verso search --dir` against `examples/` plus a temporary workspace populated with `verso new` from `docs/` and `spec/` Markdown files to verify latency and snippet quality.

### Phase 2: Semantic vector cache, HTTP embedders, and hybrid RRF

Add semantic retrieval without adding native/ML dependencies.

- **Config (`crates/verso-cli/src/cli.rs`):** Add `[search.embeddings]` to `UserConfig` (`provider`, `model`, `url`, `api_key_env`).
- **New modules under `crates/verso-cli/src/search/`:**
  - `vectors.rs`: generation-numbered `vectors.<gen>.bin` (`f16` packed) + `vectors.idx` single-commit-point index, incremental insert by `section_hash`, pruning and atomic compaction at 50% dead slots, exact cosine similarity top-K search.
  - `embed.rs`: `Embedder` trait + Ollama (`/api/embed`) and OpenAI-compatible (`/embeddings`) HTTP clients with batching (for example, 64 sections per request) and progress output to stderr on large first-time index builds.
  - `hybrid.rs`: RRF fusion combining lexical and semantic ranked lists, plus `--mode <hybrid|lexical|semantic>` and graceful fallback when the provider is unreachable.
- **Verification:**
  - Unit tests for `f16` packing/cosine accuracy, RRF ranking, section-hash deduplication (editing one section embeds only 1 new section), `--reindex` reusing cached vectors with zero embedding calls when unchanged, generation-numbered compaction at the 50% dead-slot threshold, hybrid search over partial vector coverage when the 200-section cap triggers, and provider-offline fallback.
  - Mock HTTP server tests (using `axum`, already in `verso-cli`) for both Ollama and OpenAI-compatible wire formats.

### Phase 3: Offline built-in embeddings, comments, and daemon integration

- **Built-in `model2vec` provider:** Pure-Rust static token embedding lookup. Evaluate `model2vec-rs`, or load weights with a minimal pure-Rust WordPiece tokenizer (if using the `tokenizers` crate, set `default-features = false` so the default `onig` feature does not pull in the Oniguruma C library). Lazy one-time download to `<state_dir>/models/` with SHA256 verification and an explicit opt-in prompt (or `verso search --download-model`) so `verso search` never makes unexpected network requests.
- **Comment search (`--comments`):** Index non-deleted comments from `.verso.<stem>/comments.jsonl` as a separate Tantivy/vector record type referencing the parent document and anchor line.
- **Daemon integration:** Call the `search` module from `crates/verso-cli/src/daemon.rs` file watcher events to keep the cache warm in the background and expose a `search(query, limit)` GraphQL query for `Cmd+K` search in the Svelte UI.

## Risks and open questions

1. **Default semantic behavior in Phase 3:** Built-in `model2vec` should be opt-in (configured in `config.toml` or prompted once on an interactive TTY) so `verso` never downloads a ~15 MB model silently in non-TTY scripts.
2. **Stale snapshot during long `--reindex`:** Because concurrent `verso search` calls use `File::try_lock()` on `<state_dir>/search/search.lock` and query the last committed snapshot rather than blocking, a query run mid-reindex will not see newly edited files until the reindex commits. This trade-off avoids stalling interactive searches behind a multi-minute initial embedding build.
