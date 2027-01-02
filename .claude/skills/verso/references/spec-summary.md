# verso Spec Summary

This is a condensed reference of the verso specification (the storage layout below reflects the current per-document `.verso.<stem>/` format). For the full spec, see `spec/verso-spec.md` (document format), `spec/verso-protocol.md` (sync protocol), and `spec/verso-cli.md` (CLI reference) in the verso repository.

## Table of Contents

1. [Markdown Canonicalization](#markdown-canonicalization)
2. [Revision Identity](#revision-identity)
3. [Author Identity](#author-identity)
4. [Storage Layout](#storage-layout)
5. [Merge Algorithm](#merge-algorithm)
6. [Auto-Resolution Strategies](#auto-resolution-strategies)
7. [Comments and Suggestions](#comments-and-suggestions)
8. [Assets](#assets)

## Markdown Canonicalization

Seven steps applied in order to produce a deterministic canonical form:

1. **Encoding**: UTF-8, strip BOM if present
2. **Line endings**: All CRLF/CR normalized to LF
3. **Trailing whitespace**: Lines with 2+ trailing spaces keep exactly 2 (hard break); otherwise all trailing whitespace stripped
4. **Trailing newline**: Exactly one LF at EOF
5. **Blank line collapsing**: 3+ consecutive blank lines collapsed to exactly 2
6. **Unicode NFC**: Full content normalized to NFC
7. **HTML entities**: Preserved as-is

The SHA256 of the canonical bytes is the **content hash**.

## Revision Identity

```
rev_id = SHA256(hash_preimage)
```

Hash preimage format:
```
verso-rev-v1\n
parent:<hex_id>\n          (zero or more, sorted lexicographically)
contributor:<contributor_id>\n
message:<escaped_message>\n   (omitted when there is no message)
content-hash:<sha256_hex>\n
asset:<path>:<hash>:<size>\n  (zero or more, sorted by path)
```

- Parents sorted lexicographically (byte-wise ascending)
- `contributor` is the 16-hex-char ID from `contributors.jsonl`, or a reserved identity such as `verso-merge <>`
- Message newlines escaped as `\n`, backslashes as `\\`
- No `asset:` lines when the revision has no assets, so IDs from before assets existed are unchanged
- `created_at` and `session` are stored but NOT included in hash

## Author Identity

Format: `Name <email>` (e.g., `Alice Author <alice@example.com>`)

Resolution order:
1. `.verso.<stem>/config.toml` `[author]` section
2. `VERSO_AUTHOR_NAME` + `VERSO_AUTHOR_EMAIL` env vars
3. The `[[author_rules]]` entry in the user config `~/.verso/config.toml` with the longest `path` that the document is in
4. `[author]` in the user config
5. `git config user.name` + `git config user.email`

`--agent <name>`, or else `VERSO_AGENT`, adds an agent name to that identity. The contributor ID is then computed from the email and agent name, and shown as `claude for Alice <alice@example.com>`. Blank means no agent. Never saved to `config.toml`.

## User Config (`~/.verso/config.toml`)

Keys: `default_server` (URL or `[servers]` name), `[servers]` (`name = "url"`), `[author]`, `[[author_rules]]` (`path`, a folder or a single `.md` file, absolute or starting with `~/`; `email`; and `name`, by default that of `[author]`). A rule that can't be used is skipped with a warning.

`verso share` server order: `--server`/server argument > document remote > `VERSO_SERVER` > `default_server` > built-in `https://vso.pub`. Values without `://` are `[servers]` names; unknown names are an error. Both defaults require confirmation (or `--yes`).

Auto-merge revisions use: `verso-merge <>`

## Storage Layout

Each document is identified by its **stem** — the `.md` filename without the extension. The store for `<stem>.md` is the co-located directory `.verso.<stem>/` (e.g. `notes.md` → `.verso.notes/`). Multiple documents can share a directory, each with its own store. A legacy single `.verso/` store can be upgraded to this layout with `verso migrate <file>`.

```
<stem>.md            — the working copy (checked out from HEAD content blob)
.verso.<stem>/
  HEAD                — single line: revision ID or "null"
  config.toml         — spec_version, assets_dirs, author, remotes, merge settings
  comments.jsonl      — comments and suggestions, append-only, last-record-wins per ID
  contributors.jsonl  — contributor registry, append-only, last-record-wins per ID
                        (but an earlier record's `agent` is kept if the last has none)
  objects/            — content-addressed: blobs keyed by SHA256 hex
    <content_hash>    — canonicalized Markdown bytes
    <rev_id>          — revision storage format (preimage + created-at + optional session)
  asset-blobs/        — content-addressed asset blobs, keyed by SHA256 hex
```

`[document] assets_dirs` is a list of directories (relative to the `.md` file, default `["assets"]`) that hold asset working copies. The singular `assets_dir = "<dir>"` is a deprecated alias for a one-element list; setting both keys is an error, and `verso migrate` rewrites the old key.

## Merge Algorithm

Three-way merge using diff3 (Myers diff via `similar` crate):

1. Find merge base (lowest common ancestor in revision DAG; empty doc if none)
2. Compute diffs: base→left and base→right
3. Walk change regions:
   - Both unchanged → keep
   - Only one side changed → take that side's version
   - Both changed identically → take either (same content)
   - Both changed differently → **conflict** (or attempt auto-resolution)

Merge revision properties:
- Parents sorted lexicographically
- Author: `verso-merge <>`
- Message: `auto-merge`
- These fixed values ensure deterministic merge revision IDs

## Auto-Resolution Strategies

When `auto_resolve = true` (default), verso attempts to resolve conflicts automatically:

1. **Keep-both**: Both sides inserted text at the same point (base region is empty). Keep both insertions, ordered by revision ID.
2. **Sub-line merge**: Edits within a line don't overlap at the word level. Merge word-by-word.
3. **Whitespace-only**: One side only changed whitespace. Prefer the content change.
4. **Superset**: One side's edit is a strict superset of the other's. Take the superset.

5. **Last-Writer-Wins (LWW)**: If none of the above apply, the text from the parent with the later `created_at` timestamp wins. Ties break by lex-smaller revision ID. The losing text is recoverable from the parent revision.

**Edit distance cap (§8.2.1)**: If both sides changed, to different text, and either is more than 2,000 inserted plus deleted lines from the base, the LWW winner supplies the whole document, counted as one LWW resolution.

All merges always produce clean, valid Markdown output.

## Comments and Suggestions

Stored in `comments.jsonl` as JSON objects. Key fields:

**Comment**:
- `id`: deterministic SHA256-based (first 16 hex chars)
- `type`: `"comment"`
- `thread_id`, `parent_comment_id`: threading
- `anchor`: `{rev, start, end, exact, prefix, suffix}` or `null` (document-level)
- `status`: `"active"`, `"resolved"`, `"deleted"`

**Suggestion**:
- `id`: deterministic SHA256-based (first 16 hex chars)
- `type`: `"suggestion"`
- `anchor`: always present (suggestions must reference text)
- `replacement`: the proposed replacement text
- `status`: `"pending"`, `"accepted"`, `"rejected"`, `"not_applicable"`
- `accepted_by`, `rejected_by`: contributor ID of the reviewer; `rejection_reason`: optional free text

Comment/suggestion CLI commands are implemented: `verso comment <file> add|list|resolve` and `verso suggest <file> create|list|apply|reject`. See `SKILL.md` for usage examples.

## Assets

Spec §23. Assets are versioned per revision.

- **Detection.** `verso commit` parses the canonicalized Markdown (CommonMark, GFM tables, strikethrough, task lists and footnotes) and records the media it shows from an `assets_dirs` directory: images in every form (inline, with a title, in angle brackets, by reference), and `<img>`/`<video>`/`<audio>`/`<source>` with a `src`. Nothing in code, HTML comments, front matter or escaped text counts. From an address to a path: drop `?…` and `#…`, drop one leading `/`, percent-decode once, drop `.` segments, then validate. What HEAD lists stays recorded without its directory in `assets_dirs`, but with HEAD's contents: new contents are recorded only for files in `assets_dirs`, and not for hidden ones there. Nothing is read from folders named `.verso…` or verso's state directory. A bundle's `assets_dirs` isn't used by `unpack`. Conformance cases: `spec/fixtures/assets.json`. Plain links aren't tracked. Commit warns, without failing, about a referenced asset missing from disk (HEAD's entry for it carries forward) and about an existing image in a directory outside `assets_dirs` (not for one with no directory component).
- **Revision asset list.** Each revision has an `assets` list of `{path, hash, size}` entries, one per distinct path, sorted by path. `path` includes the directory prefix (`assets/diagram.png`) and may not contain `..`, `:`, a line break, or be absolute, and a commit doesn't record one with `\`. The list goes into the revision ID preimage as `asset:` lines, so an image change alone produces a new revision. After commit, the recorded paths are authoritative; changing `assets_dirs` affects only future commits and `status`.
- **Blobs.** `.verso.<stem>/asset-blobs/<sha256>`, content-addressed, kept indefinitely unless pruned.
- **History.** `verso log` and `verso diff` report asset changes; `verso show <rev> --assets [--out DIR]` extracts a revision's recorded assets.
- **Status.** `verso status` reports, against HEAD's asset list: **new** (referenced, on disk, not in the list), **modified** (in the list and in one of the `assets_dirs`, hash differs on disk), **de-referenced** (in the list, no longer referenced), **missing** (referenced, not on disk). Files that a commit wouldn't record are listed apart, as `not recorded`.
- **Transfer scope.** `--assets <all|recent:N|head>`: `all` (default) is every blob the receiver lacks; `recent:N` is blobs referenced by the N revisions nearest HEAD (BFS over parents, ties by lex-smaller `rev_id`); `head` is only HEAD's blobs, which leaves older revisions unviewable. The specs define it for `pull` (as `assetsScope`) and `pack`; push has no scope option and must send every blob its new revisions introduce. Pull sends `haveAssetHashes` so the server skips blobs the client already has, and receivers verifying every blob's SHA256. The current CLI implements `--assets` only on `verso pack`; `push`/`pull` don't yet transfer asset blobs under the per-revision model, though revisions still carry their `asset:` lines, so a pulled store can lack blobs its revisions reference. `pack` aborts if any blob in its scope is missing.
- **Garbage collection.** `verso gc --assets` removes blobs not referenced by HEAD; `--keep-recent N` keeps blobs for the N revisions nearest HEAD (same selection as `recent:N`). It warns before deleting and reports the space reclaimed. Always opt-in.
