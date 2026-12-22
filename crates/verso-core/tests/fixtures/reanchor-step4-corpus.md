# verso Specification v1.0

> **verso** is a portable, Markdown-native document format with deterministic revision history, comments, suggestions, and optional hosted collaboration.
> The design goal is **local-first authoring + web-based review**, with deterministic merges and long-term portability.

**Status:** v1.0
**Date:** 2026-03-10

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD", "SHOULD NOT", "RECOMMENDED", "MAY", and "OPTIONAL" in this document are to be interpreted as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

---

# 1. Design Goals

verso aims to support the following properties:

### Local-first
Authors can work entirely locally with Markdown and sync later. Editing always works offline.

### Portable
A document can be exchanged via email, Git, file sharing, or hosted services without losing history or review context. Documents remain usable without hosted services.

### Deterministic
Given the same inputs, all conformant implementations MUST produce the same revision IDs, merge results, and comment re-anchoring outcomes.

### Durable
Documents remain understandable and usable even if hosted services disappear. A verso document is always a valid Markdown file.

### Review-native
Comments and suggestions are part of document state and survive merges, syncs, and format changes.

### SaaS-optional
Hosted collaboration is an optional layer. Canonical document state remains revision-based.

---

# 2. Core Concepts

## 2.1 Document

A document consists of:

- Markdown content (the working copy)
- Revision graph (an immutable DAG)
- Comments and suggestions (anchored to text)
- Metadata (contributor identity, configuration)

## 2.2 Revision

A revision is an immutable node in a document's revision DAG.

Each revision contains:

| Field | Description |
|-------|-------------|
| `rev_id` | Deterministic SHA256 identifier (see Section 4) |
| `parents[]` | Zero, one, or two parent revision IDs |
| `content_hash` | SHA256 of canonicalized Markdown content |
| `contributor` | Contributor ID referencing `contributors.jsonl` (see Section 5) |
| `message` | Commit message (optional; may be omitted for quick snapshots) |
| `assets[]` | Sorted list of asset entries referenced at this revision (see Section 23) |
| `created_at` | ISO 8601 UTC timestamp (excluded from hash) |

## 2.3 Head

The head is the revision currently considered latest by a replica. Replicas MAY temporarily have different heads.

## 2.4 Fork

A fork occurs when two revisions share a common ancestor but neither descends from the other.

```
    0
   / \
  0a  0b
```

## 2.5 Merge Revision

A merge revision has exactly two parents, sorted lexicographically:

```
parents=[rev_a, rev_b]   where rev_a < rev_b lexicographically
```

---

# 3. Markdown Canonicalization

Two conformant implementations given the same logical Markdown input MUST produce byte-identical canonical forms. The canonical form is computed by applying the following transformations **in the order listed**. Each step operates on the output of the previous step.

## 3.1 Encoding

The canonical form MUST be encoded as UTF-8. A byte order mark (BOM, U+FEFF) MUST NOT be present. If a BOM is encountered at the start of input, implementations MUST strip it before proceeding.

## 3.2 Line Ending Normalization

All line endings MUST be LF (`U+000A`). Implementations MUST convert:

- CRLF (`U+000D U+000A`) to LF
- Bare CR (`U+000D` not followed by `U+000A`) to LF

## 3.3 Trailing Whitespace

For each line, trailing whitespace MUST be handled as follows:

1. If a line ends with **two or more space characters** (`U+0020`) immediately before the line ending, the line MUST retain exactly **two trailing spaces**. This preserves the Markdown hard line break.
2. Otherwise, all trailing whitespace MUST be stripped from the end of the line. For this purpose, a **whitespace character** is any Unicode scalar value with the Unicode `White_Space` property, as enumerated in the table in §8.3.3. Implementations MUST NOT substitute a language-native "is whitespace" predicate unless it is equivalent to that table. Java's `Character.isWhitespace()`, and therefore `String.strip()` and `String.stripTrailing()`, are **not** equivalent: they exclude U+0085, U+00A0, U+2007, and U+202F, and include U+001C through U+001F. Java's `String.trim()` differs again, stripping exactly the code points ≤ U+0020 while retaining U+0085, U+00A0, U+1680, U+2000–U+200A, U+2028, U+2029, U+202F, U+205F, and U+3000.

> **Rationale:** Markdown defines a line ending with two or more spaces as a hard `<br>`. All other trailing whitespace is semantically meaningless and MUST be removed for determinism.

> **Worked example (step 1 vs. step 2):** `"x  \t\n"` canonicalizes to `"x\n"`: the line does not end in `U+0020` (it ends in a tab), so step 1 does not apply and step 2 strips the tab and both spaces. `"x\t  \n"` canonicalizes to `"x  \n"`: the line ends in two spaces, so step 1 applies and exactly two spaces are retained after the tab is stripped.

## 3.4 Trailing Newline at EOF

The canonical form MUST end with exactly one LF (`U+000A`). If the input ends with zero newlines, one MUST be appended. If the input ends with two or more trailing newlines, the excess MUST be removed so that exactly one remains.

## 3.5 Tab Preservation

Non-trailing tab characters (`U+0009`) MUST be preserved as-is. Implementations MUST NOT convert tabs to spaces or spaces to tabs. Tabs are semantically meaningful in Markdown for indentation (e.g., nested list items, code blocks). This does not conflict with §3.3 step 2, which strips trailing tabs along with other trailing whitespace.

## 3.6 Consecutive Blank Line Collapsing

A **blank line** is a position where two LF characters (`U+000A`) are adjacent with no characters between them. Equivalently, mid-document this is a line that is zero-length after trailing whitespace stripping. **These two formulations differ at document start:** a leading run of *n* LF characters contains *n − 1* blank lines by this definition, because the first LF has no preceding line to terminate. The adjacent-pair formulation is normative.

Runs of **three or more consecutive blank lines** MUST be collapsed to exactly **two consecutive blank lines** (i.e., three consecutive LF characters — mid-document, the newline ending the preceding content line plus two empty lines; at document start, see "Document start" below).

Runs of exactly one or two consecutive blank lines MUST be left unchanged.

> **Clarification:** After this step, the maximum number of consecutive LF characters between two non-empty lines is 3 (content-LF, blank-LF, blank-LF, next-content).

**Document start.** Because a leading LF run has no preceding content line, the position-independent cap of three consecutive LF characters yields two blank lines at document start under the definition above, consistent with the rest of the document. Implementations MUST NOT special-case document start.

**All-blank documents.** §3.4 is applied before this step. A document consisting only of LF characters therefore canonicalizes to a single LF, and this step is a no-op on it.

## 3.7 Unicode Normalization

All text content MUST be in Unicode Normalization Form C (NFC), as defined by [UAX #15](https://unicode.org/reports/tr15/). Implementations MUST apply NFC normalization to the entire content. If the input is already in NFC, this step is a no-op.

## 3.8 HTML Entity Preservation

HTML entities (e.g., `&amp;`, `&#x1F600;`, `&#65;`) MUST be preserved exactly as authored. Implementations MUST NOT decode, encode, or normalize HTML entities during canonicalization.

## 3.9 Summary

The canonical form is the byte sequence produced after applying steps 3.1 through 3.8 **in the order listed**. The SHA256 hash of this byte sequence is the **content hash** used in revision identity computation.

Step ordering is normative, not incidental. In particular, §3.4 (Trailing Newline at EOF) is applied before §3.6 (Consecutive Blank Line Collapsing): for a document consisting only of blank lines, §3.4 reduces the entire content to a single LF before §3.6 runs, so §3.6 has nothing left to collapse. Applying these two steps in the reverse order would produce a different result for such documents.

---

# 4. Canonical Serialization Format

All objects that are hashed or stored MUST use the serialization formats defined in this section. Determinism of the entire system depends on byte-level reproducibility of these formats.

## 4.1 Revision Object Serialization

### 4.1.1 Hash Preimage (for computing `rev_id`)

The revision ID is computed as:

```
rev_id = lowercase_hex(SHA256(hash_preimage))
```

The **hash preimage** is a byte sequence constructed as follows. Each field is terminated by a single LF (`0x0A`). Fields appear in exactly this order:

```
verso-rev-v1\n
parent:<hex_parent_1>\n
parent:<hex_parent_2>\n
contributor:<contributor_id>\n
message:<message_string>\n
content-hash:<sha256_hex_of_canonical_content>\n
asset:<path>:<hash>:<size>\n
```

Rules:

1. The first line MUST be the literal string `verso-rev-v1` followed by LF.
2. **Parent lines:** Zero or more `parent:` lines, one per parent revision. Parent hex strings MUST be lowercase. Parents MUST be listed in **lexicographic (byte-wise ascending) order**. If the revision has no parents (root revision), no `parent:` lines are present.
3. **Contributor line:** The literal `contributor:` followed by the contributor ID (see Section 5). For regular contributors, this is the 16-character hex ID from `contributors.jsonl`. For reserved identities (Section 5.5), this is the full identity string.
4. **Message line (optional):** If a commit message is provided, the literal `message:` followed by the commit message. The message MUST be NFC-normalized UTF-8. The message MUST be a single line; embedded newlines MUST be escaped as the two-character sequence `\n` (backslash, lowercase n). A literal backslash in the message MUST be escaped as `\\`. If no message is provided, the `message:` line MUST be omitted entirely from the preimage.
5. **Content-hash line:** The literal `content-hash:` followed by the lowercase hexadecimal SHA256 hash of the canonicalized Markdown content (as defined in Section 3).
6. **Asset lines (optional):** Zero or more `asset:` lines, one per entry in the revision's asset list (Section 23.2), immediately after the `content-hash:` line. Each line is the literal `asset:` followed by `<path>:<hash>:<size>`, where `path` is the asset's recorded path, `hash` is its lowercase hex SHA256, and `size` is its byte length encoded as unsigned base-10 with **no leading zeros** (`0` for a zero-length file; otherwise the shortest decimal representation, e.g. `24680`, never `024680`) — this is the same requirement Section 23.2 places on the stored field, so the preimage and storage-format encodings never diverge for the same entry. Asset lines MUST be sorted lexicographically (byte-wise ascending) by `path`. If the revision has no assets, no `asset:` lines are present, and the preimage is byte-identical to a format-1.0 revision with the same parents, contributor, message, and content hash — every revision ID predating this field remains stable.
7. The preimage ends after the final LF of the last `asset:` line, or of the `content-hash:` line if there are no assets. There MUST NOT be a trailing blank line or any additional bytes.

> **Example** (root revision, no parents):
> ```
> verso-rev-v1
> contributor:a1b2c3d4e5f67890
> message:Initial draft
> content-hash:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
> ```

### 4.1.2 Storage Format (on disk)

The on-disk representation of a revision object is the hash preimage (Section 4.1.1) — including any `asset:` lines — with the following additional fields appended **after** the last preimage line:

```
created-at:<ISO8601_UTC>\n
session:<session_id>\n
```

Rules:

1. The `created-at` value MUST be an ISO 8601 timestamp in UTC with second precision and the `Z` suffix. Example: `2026-03-06T14:30:00Z`.
2. Millisecond precision MAY be included but MUST use exactly 3 digits if present: `2026-03-06T14:30:00.123Z`.
3. The `session` line is OPTIONAL. It MUST be present only for revisions materialized from a live editing session (Section 20). Its value is the session's UUID v4. If absent, the line MUST be omitted entirely.
4. Both `created-at` and `session` are **excluded** from the hash preimage, ensuring that two replicas creating the same logical revision at different wall-clock times produce the same `rev_id`. Session checkpoints are NOT expected to be independently reproducible across replicas because they are created by a single host.
5. The `message` line is OPTIONAL in the storage format (inherited from the preimage rules in Section 4.1.1). When absent, no `message:` line appears in the stored object. Existing revisions that include a `message:` line continue to parse normally.

The stored object is written to `.verso.<stem>/objects/<rev_id>` where `<rev_id>` is the lowercase hex SHA256 of the hash preimage.

## 4.2 Comment Object Serialization

Comments are stored as JSON objects in `.verso.<stem>/comments.jsonl`. Each comment MUST conform to the following schema:

```json
{
  "id": "<comment_id>",
  "type": "comment",
  "thread_id": "<thread_id>",
  "parent_comment_id": null,
  "contributor": "<contributor_id>",
  "body": "<markdown_text>",
  "created_at": "<ISO8601_UTC>",
  "last_modified": "<ISO8601_UTC>",
  "anchor": {
    "rev": "<rev_id>",
    "start": 0,
    "end": 10,
    "exact": "selected text",
    "prefix": "context before",
    "suffix": "context after"
  },
  "status": "active",
  "resolved_at": null,
  "resolved_by": null,
  "deleted_at": null
}
```

Field definitions:

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `id` | string | REQUIRED | Deterministic comment ID (see Section 4.4) |
| `type` | string | REQUIRED | MUST be the literal `"comment"` |
| `thread_id` | string | REQUIRED | ID of the thread. For top-level comments, `thread_id` MUST equal `id`. |
| `parent_comment_id` | string/null | REQUIRED | ID of the parent comment for replies, or `null` for top-level comments. |
| `contributor` | string | REQUIRED | Contributor ID. MUST satisfy the identity constraint in Section 4.2.1. |
| `body` | string | REQUIRED | Comment text. MAY contain Markdown. MUST be NFC-normalized UTF-8. |
| `created_at` | string | REQUIRED | ISO 8601 UTC timestamp. |
| `last_modified` | string | REQUIRED | ISO 8601 UTC timestamp of last modification. |
| `anchor` | object/null | REQUIRED | Anchor object, or `null`. A `null` anchor does not by itself mean the comment is document-level. See Section 15.3 for the document-level test; a reply (non-`null` `parent_comment_id`) MUST have a `null` anchor. |
| `anchor.rev` | string | REQUIRED | Revision ID the anchor was created against. Lowercase hex. |
| `anchor.start` | integer | REQUIRED | Zero-based USV offset of selection start (see Section 9.1). |
| `anchor.end` | integer | REQUIRED | Zero-based USV offset of selection end (exclusive). MUST be >= `start`. |
| `anchor.exact` | string | REQUIRED | The exact selected text at comment creation time. |
| `anchor.prefix` | string | REQUIRED | Up to 64 USVs of context before the selection, within block boundaries. |
| `anchor.suffix` | string | REQUIRED | Up to 64 USVs of context after the selection, within block boundaries. |
| `status` | string | REQUIRED | One of: `"active"`, `"resolved"`, `"deleted"`. |
| `resolved_at` | string/null | REQUIRED | ISO 8601 UTC timestamp when resolved, or `null`. |
| `resolved_by` | string/null | REQUIRED | Contributor ID of the resolver, or `null`. |
| `deleted_at` | string/null | REQUIRED | ISO 8601 UTC timestamp when deleted, or `null`. |

On creation, `last_modified` MUST equal `created_at`.

### 4.2.1 Contributor Identity Constraint

When the `contributor` field is present, it MUST be either:

- (a) a contributor ID present in `contributors.jsonl` at the time of creation, or
- (b) a reserved contributor identity defined in Section 5.5.

For backward compatibility, implementations MAY accept legacy comments that omit the `contributor` field entirely. Conformant implementations writing new comments SHOULD always include the `contributor` field. Implementations SHOULD validate this constraint when writing a comment locally. Implementations MUST validate this constraint on push/pull: a comment whose `contributor` field is present but contains an unregistered, non-reserved value MUST be rejected.

Anchor constraints: `anchor.end` MUST be strictly greater than `anchor.start` (zero-length selections are not permitted). The sole exception is a `null` anchor (Section 15.3), which includes but is not limited to document-level comments.

### JSON Encoding Rules

When serializing to JSON for storage in `comments.jsonl`:

1. Keys MUST appear in the order listed above.
2. No extraneous whitespace: the JSON MUST be serialized in compact form (no pretty-printing).
3. Unicode characters outside the ASCII range MUST be serialized as literal UTF-8 bytes, not as `\uXXXX` escape sequences, except for control characters (`U+0000` through `U+001F`) which MUST use `\uXXXX` escapes.
4. The solidus (`/`) MUST NOT be escaped.

## 4.3 Suggestion Object Serialization

Suggestions are stored as JSON objects in `.verso.<stem>/comments.jsonl` alongside comments. Each suggestion MUST conform to:

```json
{
  "id": "<suggestion_id>",
  "type": "suggestion",
  "contributor": "<contributor_id>",
  "created_at": "<ISO8601_UTC>",
  "last_modified": "<ISO8601_UTC>",
  "anchor": {
    "rev": "<rev_id>",
    "start": 0,
    "end": 10,
    "exact": "selected text",
    "prefix": "context before",
    "suffix": "context after"
  },
  "replacement": "<replacement_text>",
  "status": "pending",
  "applied_at": null,
  "applied_in_rev": null
}
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `id` | string | REQUIRED | Deterministic suggestion ID (see Section 4.4) |
| `type` | string | REQUIRED | MUST be the literal `"suggestion"` |
| `contributor` | string | REQUIRED | Contributor ID. MUST satisfy the identity constraint in Section 4.2.1. |
| `created_at` | string | REQUIRED | ISO 8601 UTC timestamp. |
| `last_modified` | string | REQUIRED | ISO 8601 UTC timestamp of last modification. |
| `anchor` | object | REQUIRED | Same schema as comment anchors. |
| `replacement` | string | REQUIRED | Text to replace `anchor.exact`. MUST be NFC-normalized UTF-8. |
| `status` | string | REQUIRED | One of: `"pending"`, `"accepted"`, `"rejected"`, `"not_applicable"`. |
| `applied_at` | string/null | REQUIRED | ISO 8601 UTC timestamp when applied, or `null`. |
| `applied_in_rev` | string/null | REQUIRED | Revision ID where applied, or `null`. Lowercase hex. |

Suggestions are standalone objects and do not participate in comment threads. They have no `thread_id` or `parent_comment_id`. On creation, `last_modified` MUST equal `created_at`.

### 4.3.1 Contributor Identity Constraint

The contributor identity constraint for suggestions is identical to Section 4.2.1. For backward compatibility, implementations MAY accept legacy suggestion objects that omit the `contributor` field. Implementations SHOULD validate this constraint when writing a suggestion locally. Implementations MUST validate this constraint on push/pull: a suggestion whose `contributor` field is present but contains an unregistered, non-reserved value MUST be rejected.

## 4.4 Comment and Suggestion ID Generation

IDs MUST be deterministic so that two replicas creating the same object independently produce the same ID.

### Comment ID

```
comment_id = lowercase_hex(SHA256(preimage))[0:16]
```

Where `preimage` is:

```
verso-comment-v1\n
<contributor>\n
<created_at>\n
<body>\n
<parent_comment_id>\n
<anchor.rev>\n
<anchor.start>\n
<anchor.end>\n
```

Each field is terminated by LF (`0x0A`). `<contributor>` is the contributor ID. `<parent_comment_id>` is the parent comment's ID for a reply, or the literal string `null` for a top-level comment. `<anchor.start>` and `<anchor.end>` are decimal string representations. The result is the first 16 characters (8 bytes) of the lowercase hex SHA256 digest.

For a comment with a `null` anchor — which includes document-level comments (Section 15.3) and MAY also include a reply — the preimage uses sentinel values: `<anchor.rev>` = `null`, `<anchor.start>` = `0`, `<anchor.end>` = `0`.

### Suggestion ID

```
suggestion_id = lowercase_hex(SHA256(preimage))[0:16]
```

Where `preimage` is:

```
verso-suggestion-v1\n
<contributor>\n
<created_at>\n
<replacement>\n
<anchor.rev>\n
<anchor.start>\n
<anchor.end>\n
```

### Collision Handling

The 16-character (64-bit) truncated ID provides sufficient collision resistance for the expected scale per document. In the unlikely event of a collision, implementations MUST reject the second object and require the user to modify the `created_at` timestamp and retry.

---

# 5. Contributor Identity

## 5.1 Contributors Table

Each verso document maintains a `contributors.jsonl` file in `.verso.<stem>/` that records all contributors who have acted on the document.

### 5.1.1 Contributor ID

A contributor ID is computed deterministically from an email address:

```
contributor_id = lowercase_hex(SHA256(lowercase(email)))[0:16]
```

The email address MUST be lowercased before hashing. The result is the first 16 characters (8 bytes) of the lowercase hex SHA256 digest.

> **Example:**
> Email: `alice@example.com`
> SHA256 of `alice@example.com` = `ff8d9819fc0e12bf...`
> Contributor ID: `ff8d9819fc0e12bf`

### 5.1.2 Contributor Record

Each contributor record is a JSON object:

```json
{
  "id": "<contributor_id>",
  "name": "Display Name",
  "email": "user@example.com"
}
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `id` | string | REQUIRED | 16-character hex contributor ID (Section 5.1.1) |
| `name` | string | REQUIRED | Display name (NFC-normalized UTF-8) |
| `email` | string | REQUIRED | Email address |

### 5.1.3 Registration

Contributors are registered implicitly. When a contributor performs any action that records their identity (commit, comment, suggest, resolve), the implementation MUST ensure a record for that contributor exists in `contributors.jsonl`. If no record exists, the implementation MUST append one.

There is no explicit `verso contributor add` command.

### 5.1.4 Merge Semantics

When merging two documents (via unpack, pull, or merge), contributors tables are merged as a **union** by contributor ID. The result MUST be sorted by `id` lexicographically. This is conflict-free: if both sides contain a record with the same `id`, either record MAY be kept (they represent the same contributor).

## 5.2 Contributor Identity Resolution

A contributor's name and email are resolved from the following sources, in precedence order:

1. Command-line options (if applicable)
2. Environment variables (`VERSO_AUTHOR_NAME`, `VERSO_AUTHOR_EMAIL`)
3. Global config (`~/.verso/config.toml`, see Section 5.3)
4. Git config fallback (`user.name`, `user.email`)

Implementations MAY cache the resolved identity in an `[author]` section of the document's `.verso.<stem>/config.toml`. A cached identity takes precedence over sources 2–4, so later changes to the environment or global config do not affect a document that already has one. The cache is local CLI state, not part of the document format (Appendix E).

If a name and email cannot be resolved when a command requires a contributor identity (e.g., `verso commit`), the implementation MUST fail with an error instructing the user to configure their identity.

The resolved name and email are used to compute the contributor ID and to populate the contributor record in `contributors.jsonl`.

## 5.3 Global Configuration

The global user configuration file lives at `~/.verso/config.toml`, where `~` is the user's home directory (`$HOME`; on Windows, `%USERPROFILE%` when `HOME` is unset). It holds settings shared by every document on the machine:

```toml
# Server `verso share` uses when nothing more specific is given (Section 25.7).
# A URL, or a name from [servers].
default_server = "https://vso.pub"

# Named servers, usable wherever a server is accepted (`--server local`).
[servers]
local = "http://localhost:3894"
staging = "https://staging.example"

# Default contributor identity (Section 5.2).
[author]
name = "Alice Author"
email = "alice@example.com"
```

| Key | Type | Description |
|-----|------|-------------|
| `default_server` | string | Server for `verso share` when no flag, document remote, or `VERSO_SERVER` gives one. A URL or a `[servers]` name. Replaces the built-in default. |
| `[servers]` `<name>` | string | A server base URL (`https://`, or `http://` for a server such as a local development one; see below). |
| `[author]` `name`, `email` | string | Contributor identity, used when both are non-empty. |
| `[defaults]` `home` | string | Directory where documents fetched by URL are stored (default `~/verso`). |

Server values (`--server`, the positional server argument of `verso share`, `VERSO_SERVER`, `default_server`) are resolved the same way:

1. A value containing `://` is a URL. It MUST start with `http://` or `https://`, and it MUST NOT contain a query string (`?`) or fragment (`#`); implementations MUST reject any other URL with an error rather than repair it. For the positional argument only, implementations MAY use just the scheme, host and port of an otherwise valid URL, so a document URL such as `https://example.com/d/DOC_ID/slug` names its server.
2. Otherwise it is a name, and implementations MUST look it up in `[servers]`.
3. A name not in `[servers]` MUST be an error. Implementations MUST NOT fall back to another source, so a mistyped name never publishes to a different server.

Every server value above, including a `[servers]` entry and `default_server`, counts as a URL the user gave explicitly for the transport rule in Section 18.3, so implementations MAY accept `http://` there. The built-in default server MUST use HTTPS.

A missing file is equivalent to an empty one. A file that exists but cannot be read or parsed MUST be an error for any command that consults it, rather than being treated as empty. `verso share` consults the file only when it needs a value from it: to resolve a name, or when no flag, document remote, or `VERSO_SERVER` gives a server. Unknown keys MUST be ignored.

Document remotes (`[remotes]` in `.verso.<stem>/config.toml`) stay per-document, because each one carries the `doc_id` for that document. A user config server is only an address; it has no `doc_id`.

The file itself is outside the document format: it is never stored in `.verso.<stem>/`, and no part of the format (revision hashing, merge, bundles) reads it. Values resolved from it still reach a document the same way as values from any other source. An identity from `[author]` becomes the contributor of the revisions, comments and suggestions it creates, so its contributor ID is part of their ID preimages (Sections 4.1.1 and 4.4), and it is registered in `contributors.jsonl` and may be cached in the document config (Section 5.2). A server resolved from it is recorded in the document's remote after `verso share`. The rules above apply to CLI implementations that read the file.

## 5.4 Authentication and Signing

In v1.0, contributor identity is **self-asserted**. There is no authentication mechanism and no cryptographic signing. Future versions MAY add Ed25519 signatures over revision objects.

Implementations MUST NOT reject revisions based on contributor identity in v1.0.

## 5.5 Reserved Contributor Identities

The following contributor identities are special cases that do not follow the standard contributor ID format:

- `verso-merge` — used for automatic merge revisions (Section 12.1). This identity is NOT registered in `contributors.jsonl`.
- `session:<session_id>` — used for live editing session checkpoints (Section 20.2). This identity is NOT registered in `contributors.jsonl`.
- `anonymous` — used for unauthenticated web-UI contributors. This identity is NOT registered in `contributors.jsonl`.

Implementations MUST accept these identities without validation errors wherever a contributor ID is required (including in comments and suggestions). They are stored directly in the `contributor` field of the object, not as 16-character hex IDs.

When validating the contributor identity constraint on push/pull (Sections 4.2.1 and 4.3.1), reserved identities MUST be accepted without consulting `contributors.jsonl`.

---

# 6. On-Disk Storage Layout

## 6.1 Store Naming

Each verso document is identified by a **stem** — the `.md` filename without the `.md` extension. The store for `<stem>.md` is the directory `.verso.<stem>/`, co-located with the working copy file.

Examples:
- `notes.md` → `.verso.notes/`
- `meeting-2026.md` → `.verso.meeting-2026/`

Stems MUST match `[a-zA-Z0-9_][a-zA-Z0-9_.-]*` (no leading dot, no path separators). Implementations MUST reject stems that would produce a store name conflicting with an existing directory.

Multiple documents MAY coexist in the same directory, each with its own store:

```
notes/
  meeting.md
  essay.md
  assets/
  .verso.meeting/
    ...
  .verso.essay/
    ...
```

## 6.2 Directory Structure

```
<stem>.md                    # Working copy (checked out from HEAD content blob)
<assets_dirs>/                # Asset working copies (paths configured via assets_dirs; default ["assets"]; optional, see Section 23)
.verso.<stem>/
  config.toml                # Document configuration
  HEAD                       # Current head revision ID
  objects/                   # Content-addressed object store
  comments.jsonl             # Comment and suggestion store
  contributors.jsonl         # Contributor registry
  asset-blobs/               # Content-addressed asset blob cache (Section 23)
```

## 6.3 File Descriptions

### `<stem>.md` (Working Copy)

The working copy is the editable Markdown file. Authors edit it directly. It MUST be co-located with its store directory.

The working copy represents uncommitted state. It MAY differ from the content of the HEAD revision blob in `.verso.<stem>/objects/`.

The working copy is a checked-out view of the HEAD content blob. Implementations MUST warn before overwriting uncommitted working copy changes during any operation that advances HEAD.

### `.verso.<stem>/config.toml`

A TOML file containing document-level configuration. It MUST contain at minimum:

```toml
spec_version = "1.0"
```

The optional `[document]` section configures document behavior:

```toml
[document]
assets_dirs = ["assets"]   # Paths relative to working copy location; default ["assets"]
# assets_dir = "assets"    # Deprecated singular alias, equivalent to a one-element assets_dirs list
```

Remote replicas are configured in a `[remotes]` section (see the "Remotes" subsection below).

Unknown sections SHOULD be preserved by implementations.

### `.verso.<stem>/HEAD`

A plain text file containing exactly one line: the lowercase hexadecimal SHA256 hash of the current head revision, followed by a single LF.

If the repository has no commits (freshly initialized), HEAD MUST contain `null` followed by LF.

### `.verso.<stem>/objects/`

Content-addressed objects. Each object is stored as a file named by its lowercase hex SHA256 hash. Two object types are stored:

1. **Revision objects** — serialized as defined in Section 4.1.
2. **Content blobs** — the raw canonicalized Markdown content.

Implementations MAY use a two-level directory structure for performance (e.g., `objects/a3/f1b9c0...`) but MUST also accept a flat structure.

### `.verso.<stem>/comments.jsonl`

A JSON Lines file (one JSON object per line) containing all comments and suggestions. Each line MUST conform to the schemas in Sections 4.2 and 4.3. Lines MUST be separated by LF. The file MUST end with a trailing LF.

The file is append-only. New records MUST be appended. When an object is updated, a new line with the same `id` and updated fields MUST be appended. Readers MUST use the last line for a given `id` as the authoritative record. Implementations MAY periodically compact the file by retaining only the latest record per `id`.

### `.verso.<stem>/contributors.jsonl`

A JSON Lines file (one JSON object per line) containing all registered contributors. See Section 5.1.2 for the schema. Append-only with last-record-wins semantics per `id`.

### `.verso.<stem>/asset-blobs/`

Content-addressed binary asset blobs. See Section 23 for the full asset specification.

### Remotes in `config.toml`

Remote replicas are configured in the `[remotes]` section of `.verso.<stem>/config.toml`. Each remote is a key-value pair where the key is the remote name and the value is an inline table:

```toml
[remotes]
origin = { url = "https://example.com", doc_id = "DOC_ID" }
```

Remote names MUST match `[a-zA-Z0-9_-]+`. Each remote MUST have a `url` (server base URL) field and MAY include a `doc_id` field containing the server-assigned document identifier. After the first successful `verso share`, implementations MUST persist the returned `doc_id` in `config.toml`. Operations that require a server-side document MUST NOT proceed unless `doc_id` is present. The `url` SHOULD use `https://`; implementations MAY accept an `http://` URL the user gives explicitly (for example, for a local development server; see Section 18.3).

## 6.4 Initialization

`verso new <stem>` (or `verso new <stem>.md`) MUST:

1. Reject if `.verso.<stem>/` already exists in the current directory.
2. Create `.verso.<stem>/` with the directory structure above.
3. Write `HEAD` containing `null\n`.
4. Write empty `comments.jsonl` and `contributors.jsonl`.
5. Write `config.toml` containing `spec_version = "1.0"`.
6. Create `<stem>.md` as an empty file if it does not already exist.

If a file argument has an extension other than `.md` (e.g., `.txt`, `.rst`), implementations MUST reject it with an error. Bare stems without an extension MUST be accepted and MUST be treated as if `.md` were appended.

## 6.5 Working Copy Model

- `<stem>.md` is the **mutable** editing surface. Authors modify it freely.
- `.verso.<stem>/` is the **append-only** internal store. Its contents MUST NOT be edited by hand.
- `verso commit <stem>.md` reads the working copy, canonicalizes it, and writes the result into `.verso.<stem>/objects/`.
- `verso status <stem>.md` compares the canonicalized working copy hash against HEAD's content hash.
- After any operation that advances HEAD, the working copy SHOULD be updated to match, unless uncommitted changes are present (the implementation MUST warn).

## 6.6 Store Discovery

Implementations MUST locate the store for a given file by looking for `.verso.<stem>/` co-located with the file. Walk-up search through parent directories MUST NOT be performed. If `.verso.<stem>/` does not exist alongside `<stem>.md`, implementations MUST fail with an error.


---

# 7. Revision Graph Rules

## 7.1 Immutability

Revisions MUST never be modified once created.

## 7.2 Parent Ordering

Parent revision IDs MUST be sorted lexicographically (byte-wise ascending comparison of hex strings).

## 7.3 Revision Types

| Type | Parents | Description |
|------|---------|-------------|
| Root | `[]` | Initial revision, no parents |
| Normal | `[parent]` | Single parent |
| Merge | `[rev_a, rev_b]` | Two parents, sorted lexicographically |

## 7.4 Invariants

1. A revision's `rev_id` MUST NOT appear in its own `parents` list. Implementations MUST reject such revisions.
2. A revision MUST NOT have duplicate entries in `parents[]`. Implementations MUST reject duplicates.
3. A revision MUST have at most 2 parents. N-way merges are performed sequentially (see Section 10).

---

# 8. Diff and Merge Algorithm

## 8.1 Line Diffing

Implementations MUST use the Myers diff algorithm as described in:

> Eugene W. Myers, "An O(ND) Difference Algorithm and Its Variations", *Algorithmica* 1(2), 1986, pp. 251-266.

Input processing:

1. The input document MUST be split into lines by LF (`U+000A`).
2. Each line includes its terminating LF, except possibly the final line.
3. Lines MUST be compared by byte-exact equality after canonicalization.
4. The diff output is an ordered sequence of edit operations transforming the source into the target.

## 8.2 Three-Way Merge

Implementations MUST use the diff3 merge algorithm as described in:

> Sanjeev Khanna, Keshav Kunal, and Benjamin Pierce, "A Formal Investigation of Diff3", *FSTTCS 2007*, LNCS 4855, pp. 485-496.

Given base **B**, left **A**, right **C**:

1. Compute `diff(B, A)` and `diff(B, C)` using Myers (Section 8.1).
2. Identify **stable spans** — maximal regions of **B** unchanged in both **A** and **C**.
3. For each region between stable spans:
   - **Changed in A only:** take text from **A**.
   - **Changed in C only:** take text from **C**.
   - **Changed in both identically:** take either (they are byte-identical).
   - **Changed in both differently:** attempt auto-resolution (Section 8.3). If no auto-resolution applies, resolve via Last-Writer-Wins (Section 8.3.5).
4. Stable spans MUST appear verbatim in the merged output.

## 8.3 Auto-Resolution Rules

When both sides change a region differently, implementations MUST attempt the following auto-resolution strategies **in order**. If none apply, Last-Writer-Wins (Section 8.3.5) is used as the final fallback. These rules are normative — all conformant implementations MUST apply them identically to preserve determinism. Strategies 8.3.1–8.3.4 MAY be disabled via the `--no-auto-resolve` flag or the `auto_resolve` config key (Section 8.3.6).

### 8.3.1 Keep Both (Pure Insertions)

When the base region is empty (both sides insert at the same point without replacing any base text):

- Keep both insertions in the output.
- The insertion from the side with the **lexicographically smaller revision ID** MUST appear first.

### 8.3.2 Whitespace-Only Conflicts

When one side's changes differ from the base only in whitespace (identical non-whitespace tokens per line, where whitespace is defined as in Section 8.3.3) and the other side changes content:

- Take the content change, discarding the whitespace-only change.
- At least one side MUST have the same number of lines as the base for this rule to apply. A side is eligible for the whitespace-only check only if its line count equals the base line count. If only one side is eligible, only that side is checked.

### 8.3.3 Sub-Line Merge (Word-Level)

**Word tokenization.** A **word token** is produced by splitting the line at whitespace boundaries while keeping each whitespace character attached to the preceding token (i.e., a split-inclusive strategy). A **whitespace character** is any Unicode scalar value with the Unicode `White_Space` property. The complete set is:

| Codepoint(s)  | Name(s)                              |
|---------------|--------------------------------------|
| U+0009        | CHARACTER TABULATION (tab)           |
| U+000A        | LINE FEED                            |
| U+000B        | LINE TABULATION (vertical tab)       |
| U+000C        | FORM FEED                            |
| U+000D        | CARRIAGE RETURN                      |
| U+0020        | SPACE                                |
| U+0085        | NEXT LINE (NEL)                      |
| U+00A0        | NO-BREAK SPACE                       |
| U+1680        | OGHAM SPACE MARK                     |
| U+2000–U+200A | EN QUAD through HAIR SPACE           |
| U+2028        | LINE SEPARATOR                       |
| U+2029        | PARAGRAPH SEPARATOR                  |
| U+202F        | NARROW NO-BREAK SPACE                |
| U+205F        | MEDIUM MATHEMATICAL SPACE            |
| U+3000        | IDEOGRAPHIC SPACE                    |

Note: characters that act as line terminators (U+000A–U+000D, U+0085, U+2028, U+2029) do not appear as *interior* characters within a single logical line after line splitting; however, U+000A (LINE FEED) is retained as the terminating character of each non-final line (see §8.1), so these code points are listed here primarily for completeness.

> **Version stability:** The table above is **normative for verso** and takes precedence over any particular Unicode version's `PropList.txt`. The `White_Space` property is not covered by the Unicode property stability policy; its membership has changed across versions (U+180E MONGOLIAN VOWEL SEPARATOR was `White_Space=yes` through Unicode 6.2 and `White_Space=no` from Unicode 6.3). The table matches `White_Space` for Unicode 6.3 through 17.0. Implementations relying on a runtime `White_Space` lookup MUST verify their Unicode version agrees with this table.

For example, the line `"the quick\u{00A0}fox"` tokenizes as `["the ", "quick\u{00A0}", "fox"]`. Punctuation is not a split point — `"don't"` is a single token.

When both sides have the same number of lines as the base:

- For each line, compute a word-level diff using the tokenization above from base to each side.
- If no word-level edit ranges overlap between the two sides, merge both sets of word-level edits into the output line.
- If any word-level ranges overlap on any line, this strategy does not apply.
- The merged line MUST preserve the newline terminator if the base line had one. If it does not, this strategy does not apply.

### 8.3.4 Superset Edits (Contiguous Subset)

When one side's output lines appear as a **contiguous block** within the other side's output lines (i.e., as a prefix, suffix, or interior window):

- Take the longer (superset) side's output.
- This rule MUST NOT apply when either side's output is empty (to avoid silently reverting deletions).
- This rule MUST NOT apply when the match is non-contiguous (subsequence). Only contiguous sliding-window matches of length N qualify (i.e., the shorter side's lines appear as consecutive elements within the longer side).

### 8.3.5 Last-Writer-Wins (LWW)

When all auto-resolution strategies above fail, implementations MUST resolve the conflict using Last-Writer-Wins:

**`created_at` canonicalization:** If a revision's `created_at` value is ambiguous (i.e., the same `rev_id` appears in multiple storage records, sync payloads, or bundle imports with differing timestamps), implementations MUST use the earliest `created_at` timestamp among all seen instances as the single canonical value before performing any comparison below. Implementations SHOULD canonicalize at ingestion time by updating the stored `created_at` to the minimum seen value whenever a lower timestamp arrives via sync or bundle import.

1. Compare the canonical `created_at` timestamps of the two parent revisions.
2. The text from the parent with the **later** timestamp wins.
3. If timestamps are equal, the text from the parent with the **lexicographically smaller** revision ID wins (consistent with existing conventions).
4. Only the winner's text appears in the output — no conflict markers, no HTML comments.
5. The losing text is always recoverable from the parent revision's content in the DAG.

Implementations MUST report the number of LWW resolutions to the user (e.g., `"2 overlapping edit(s) resolved (last-writer-wins)"`).

**Rationale:** This ensures `document.md` is always valid, renderable Markdown. The LWW case is rare — auto-resolution handles most conflicts. The losing text remains accessible via `verso show` on the parent revision.

### 8.3.6 Disabling Auto-Resolution

- The CLI MUST support a `--no-auto-resolve` flag on `verso merge`.
- Implementations MUST support an `auto_resolve` key in `[merge]` section of `config.toml` (default: `true`).
- When disabled, strategies 8.3.1–8.3.4 are skipped. LWW (Section 8.3.5) still applies as the final fallback — merges always produce clean output.

## 8.4 Determinism Guarantee

Two conformant implementations given the same **B**, **A**, **C** MUST produce byte-identical merge output, provided all inputs have been canonicalized per Section 3 and auto-resolution settings are identical.

Additional constraints:

- Non-conflicting hunks MUST appear in document order.
- Implementations MUST NOT reorder, coalesce, or split merge regions beyond what diff3 and auto-resolution (Section 8.3) produce.

---

# 9. Merge Base (LCA) Algorithm

## 9.1 Definitions

- **Ancestor:** Revision X is an *ancestor* of revision Y if there exists a directed path from Y to X following parent edges. Every revision is an ancestor of itself.
- **Lowest Common Ancestor (LCA):** Revision X is an LCA of A and B if X is an ancestor of both A and B, and no proper descendant of X is also an ancestor of both A and B.

## 9.2 Algorithm

Implementations MUST compute all LCAs using a BFS from both input revisions simultaneously:

1. Initialize two BFS queues, one seeded with revision A and one with revision B.
2. Expand both queues in lockstep, following parent edges.
3. An LCA candidate is any revision visited by both searches.
4. Once a candidate is found at depth *d*, continue until both queues exhaust depth *d*.
5. Discard any candidate that is an ancestor of another candidate.

## 9.3 Merge Base Selection

| Condition | Merge base |
|-----------|------------|
| Exactly one LCA | That LCA |
| Multiple LCAs (criss-cross) | Lexicographically smallest LCA by `rev_id` |
| No common ancestor (disjoint histories) | Empty document (zero lines) |

---

# 10. N-Way Divergence

When more than two head revisions exist, implementations MUST resolve them via sequential pairwise merges.

## 10.1 Procedure

Given heads `heads[0], heads[1], ..., heads[N-1]`:

1. Sort all head revision IDs lexicographically.
2. Let `M_0 = heads[0]`.
3. For `i` from 1 to N-1: compute `M_i = merge(M_{i-1}, heads[i])`.
4. The final result is `M_{N-1}`.

## 10.2 Clean Intermediate Results

All pairwise merges produce clean output (via auto-resolution and LWW per Section 8.3). Subsequent merges operate on valid Markdown.

## 10.3 Anchor Re-Anchoring During N-Way Merge

Comment and suggestion anchors MUST be re-anchored only once, against the final merge result — NOT after each intermediate pairwise step.

---

# 11. Merge Output Format

## 11.1 Always-Clean Output

Verso merges MUST always produce clean, valid Markdown. There are no conflict markers. All overlapping edits that cannot be auto-resolved are handled by Last-Writer-Wins (Section 8.3.5).

## 11.2 Metadata Comment Escaping

User content containing HTML comments matching the pattern `<!-- verso:` MUST be escaped to prevent interpretation as verso metadata. Implementations MUST insert a zero-width space (`U+200B`) after `<!--`, producing `<!--\u200B verso:`. This escaping MUST be applied during `verso commit` (before storing content) and reversed when reading content for display.

---

# 12. Merge Authorship

## 12.1 Automatic Merge Revisions

When a merge is performed, the revision MUST use:

- **Contributor:** `verso-merge` (a reserved identity per Section 5.5, stored directly in the `contributor` field)
- **Message:** `auto-merge`

**Rationale:** When two replicas independently compute the same automatic merge, they MUST produce identical revision IDs. Fixed sentinel values ensure the `contributor:` and `message:` lines in the hash preimage match.

## 12.2 Reserved

This section previously documented manual conflict-resolution revisions. Since all merges now resolve cleanly (Section 8.3.5), manual conflict resolution is no longer needed.

---

# 13. Comment and Suggestion Anchoring

Anchors use two mechanisms for locating text across revisions:

1. **Position anchor** — character offsets into the document
2. **Quote/context anchor** — surrounding text for fuzzy relocation

## 13.1 Character Offset Semantics

All offsets are 0-indexed counts of **Unicode scalar values** (USVs). A Unicode scalar value is any Unicode code point except high-surrogate and low-surrogate code points (U+0000 to U+D7FF and U+E000 to U+10FFFF).

This matches:
- Rust's `char` type and `str::chars().count()`
- Python's `len(s)` on a `str` (NFC form)
- JavaScript's `[...str].length`

## 13.2 Prefix/Suffix Capture

When an anchor is created, implementations MUST capture:

- **Prefix:** Up to 64 USVs immediately before the selection, within the same block-level element. MUST NOT cross block boundaries.
- **Suffix:** Up to 64 USVs immediately after the selection, within the same block-level element. MUST NOT cross block boundaries.
- Both are truncated at document boundaries.

**Block boundaries** are defined as positions between adjacent block-level constructs per the [CommonMark specification](https://spec.commonmark.org/): paragraphs, headings (ATX and setext), fenced and indented code blocks, block quotes, list items, thematic breaks, and HTML blocks. A blank line between two paragraphs constitutes a block boundary. Prefix and suffix capture MUST stop at the nearest preceding or following block boundary, respectively.

## 13.3 Anchor Structure

```json
{
  "rev": "<rev_id>",
  "start": 0,
  "end": 10,
  "exact": "selected text",
  "prefix": "context before",
  "suffix": "context after"
}
```

---

# 14. Re-Anchoring Algorithm

Given an anchor **A** created at revision **R_old**, to re-anchor to revision **R_new**, implementations MUST execute the following steps in order, stopping at the first step that produces a result.

For comment anchors specifically, re-anchoring operates on thread roots only (see Section 15.1); a reply has no anchor state of its own and is never re-anchored independently (see Section 15.2). Suggestion anchors (Section 16) are unaffected by this scoping.

**Precondition:** If R_new content is empty and A.exact is non-empty, the anchor is ORPHANED without executing any steps. If R_new content is empty and A.exact is empty (which should not occur per Section 4.2's constraint that `end > start`), the anchor is ATTACHED at [0, 0).

## 14.1 Step 1 — Exact Position Match

Extract text at `[A.start, A.end)` in **R_new**. If it byte-equals `A.exact`, the anchor is **ATTACHED** at the original position. Done.

## 14.2 Step 2 — Exact Text Search

Find all occurrences of `A.exact` in **R_new** by byte-exact equality.

- **One** occurrence: **ATTACHED** at that position.
- **Zero** occurrences: proceed to Step 2b.
- **Multiple** occurrences: proceed to Step 3.

### 14.2b Step 2b — Whitespace-Normalized Text Search

If Step 2 finds zero byte-exact occurrences, implementations MUST attempt a
whitespace-normalized search before proceeding to Step 4:

1. Define `normalize_ws(s)` as collapsing each maximal run of one or more
   Unicode whitespace characters in `s` (including hard line-wraps) to a
   single U+0020 SPACE.
2. Compute `normalize_ws(A.exact)` and find all occurrences of it within
   `normalize_ws(R_new content)`, by exact equality.
3. Map each match's offsets in the normalized text back to the corresponding
   USV offset range in the (un-normalized) **R_new** content.

- **One** occurrence: **ATTACHED** at the corresponding source span, with
  `exact` left unchanged as `A.exact` (not the source span's raw text, which
  may differ in whitespace).
- **Zero or multiple** occurrences: proceed to Step 4.

> **Rationale (whitespace-normalized fallback).**
> Anchors are frequently captured from rendered text, where hard-wrapped
> source lines are joined by a single space and other whitespace is
> collapsed. A byte-exact search (Step 2) against hard-wrapped Markdown
> source then finds nothing for such anchors even though the referenced text
> is present verbatim modulo whitespace, forcing every one into Step 4's
> fuzzy search on every re-anchor. Step 2b resolves the unambiguous case
> directly and cheaply; ambiguous or absent normalized matches still fall
> through to Step 4 rather than being scored here, keeping this step simple
> and deterministic.

### 14.2c Step 2c — Markdown-Normalized Text Search

If Step 2b finds zero normalized matches, implementations MUST attempt a
Markdown-normalized search before proceeding to Step 4:

1. Render **R_new** content to plain text by parsing it as Markdown and
   concatenating the text content of all inline nodes — stripping emphasis,
   strong, inline-code, link, image, heading, and list-marker syntax while
   keeping the underlying text (e.g. `**bold**` → `bold`, `` `code` `` →
   `code`, `[text](url)` → `text`, `![alt](url)` → `alt`) — then apply the
   same whitespace normalization as Step 2b (`normalize_ws`) to the result.
   Track a byte-offset map from each position in this normalized plain text
   back to the corresponding byte offset in the (un-normalized) **R_new**
   content.
2. Compute `normalize_ws(A.exact)` and find all occurrences of it within the
   normalized plain text from step 1, by exact equality.
3. Map each match's offsets back to the corresponding USV offset range in
   **R_new** using the offset map from step 1.

- **One** occurrence: **ATTACHED** at the corresponding source span, with
  `exact` left unchanged as `A.exact` (not the source span's raw text, which
  may differ in Markdown syntax and/or whitespace).
- **Zero or multiple** occurrences: proceed to Step 4.

For a pending suggestion, a Step 2c or Step 4 match whose source span differs from `A.exact` beyond whitespace does not move the anchor; see Section 16.2.

> **Rationale (Markdown-normalized fallback).**
> Anchors captured from rendered DOM text lose inline Markdown syntax in
> addition to hard-wrap whitespace — a comment anchored on `"...delivers.**
> Wins..."` in the browser stores `"...delivers. Wins..."` once the browser
> strips the `**` bold markers. Step 2b's whitespace-only normalization can't
> recover this, so such anchors kept falling through to Step 4's fuzzy search
> on every re-anchor even after Step 2b shipped. Step 2c mirrors what the
> renderer already did before capturing `exact`, resolving the unambiguous
> case directly; ambiguous or absent matches still fall through to Step 4.

## 14.3 Step 3 — Context-Scored Exact Matches

For each occurrence found in Step 2, compute a context score:

```
score = (prefix_similarity * 0.4)
      + (suffix_similarity * 0.4)
      + (position_proximity * 0.2)
```

Where:

- `prefix_similarity = similarity(A.prefix, candidate_prefix)` using the metric in Section 14.5
- `suffix_similarity = similarity(A.suffix, candidate_suffix)`
- `position_proximity = 1.0 - (abs(A.start - candidate_start) / document_length)`. If `document_length` is 0, `position_proximity = 1.0`.

Select the highest-scoring candidate.

- Score >= 0.7: **ATTACHED**.
- Score < 0.7: **ORPHANED**.

> **Rationale (context weights and threshold).**
> The weights (prefix 0.4, suffix 0.4, position 0.2) prioritize textual context over spatial proximity: prefix + suffix account for 80% of the score, while position proximity (20%) provides locality signal without dominating. This reflects the observation that real-world edits often move text structurally (changing position) while the surrounding context remains stable.
>
> The 0.7 threshold ensures that an anchor with matching prefix and suffix is always ATTACHED even if its position has shifted to the opposite end of a non-empty document: in that case `position_proximity` is very close to 0, so the score is approximately `0.4 + 0.4 + position_proximity ≈ 0.8 > 0.7`. Conversely, position proximity alone (max 0.2) can never push an anchor past the threshold — textual evidence is always required. These constants are fixed in the spec rather than configurable to preserve deterministic convergence across replicas.

## 14.4 Step 4 — Fuzzy Search

Define a search window centered on `A.start`, extending 500 USVs in each direction (clamped to document boundaries):

```
document_length = len(R_new content) in USVs
window_start = max(0, A.start - 500)
window_end   = min(document_length, A.start + len(A.exact) + 500)
```

If `window_start >= window_end`, the anchor is **ORPHANED**.

> **Rationale (500 USV search window).**
> A 500-USV window in each direction covers the range of localized edits: in common writing systems this roughly corresponds to the text span of a typical paragraph (on the order of a few hundred USVs), though the exact mapping from "characters" to USVs is content-dependent. This keeps the per-anchor fuzzy search cost bounded to a small, localized region of the document while still capturing edits that shift text within the same section. Wholesale document restructuring — which moves text far beyond this window — should orphan anchors, since the structural context has changed too much for reliable placement. Like the other thresholds, this value is fixed to ensure deterministic behavior across implementations.

Within this window, examine all substrings of length `L` where:

```
floor(len(A.exact) * 0.8) <= L <= ceil(len(A.exact) * 1.2)
```

Compute `similarity(A.exact, substring)` for each. Select the best match (ties broken per Section 14.6).

| Best similarity | Result |
|-----------------|--------|
| >= 0.92 | **ATTACHED** |
| >= 0.80 and < 0.92 | **STALE** — flag for user review |
| < 0.80 | **ORPHANED** |

For a pending suggestion, a match whose text differs from `A.exact` beyond whitespace does not move the anchor; see Section 16.2.

> **Rationale (fuzzy thresholds).**
> At 0.92, approximately 1 edit per 13 characters is tolerated — e.g., "implementation" → "implementatian" (1 substitution in 14 characters, similarity ≈ 0.93). Single typo corrections, minor whitespace changes, and small rewording stay ATTACHED without user intervention.
>
> The 0.80–0.92 STALE band corresponds to roughly 10–20% of characters edited — for example, 1 edit in 6–12 characters, or 2 edits in 10–24 characters. The text has changed enough that the anchor placement may no longer reflect the author's intent, warranting review, but is still plausibly related to the original referent.
>
> Below 0.80, divergence is too high to trust the match. The intended referent is ambiguous, and silently attaching to a poor match would be worse than orphaning.

## 14.5 Similarity Metric

Implementations MUST use **normalized Levenshtein distance**:

```
similarity(a, b) = 1.0 - (levenshtein_distance(a, b) / max(len(a), len(b)))
```

Where:
- `len(x)` counts Unicode scalar values.
- `levenshtein_distance(a, b)` is the minimum number of single-USV insertions, deletions, and substitutions to transform `a` into `b`.
- If both `a` and `b` are empty, `similarity(a, b) = 1.0`.

## 14.6 Tie-Breaking

When multiple candidates produce identical scores or similarity values:

1. Prefer the candidate closest to `A.start` (minimum `abs(A.start - candidate_start)`).
2. If tied, prefer the smallest start offset.
3. If still tied, prefer the lexicographically smallest matched text (byte-order).

---

# 15. Comment Thread Semantics

## 15.1 Thread Structure

A thread is a top-level comment and its replies. The top-level comment has `thread_id == id` and `parent_comment_id == null`. Replies have `thread_id` matching the top-level comment's `id` and `parent_comment_id` set to the comment being replied to.

Replies within a thread MUST be displayed in `created_at` order (ascending). If two replies have identical `created_at`, they MUST be ordered by `id` lexicographically.

## 15.2 Anchor States

| State | Meaning |
|-------|---------|
| ATTACHED | Anchor reliably placed in current revision |
| STALE | Anchor placed but text has changed; flagged for review |
| ORPHANED | Anchor text removed or unrecoverable |

Threads MUST never be silently deleted. ORPHANED threads retain their original `exact` text for reference.

A reply has no anchor state of its own; it inherits its thread root's anchor state.

## 15.3 Document-Level Comments

A **top-level** comment MAY have a `null` anchor, indicating it applies to the document as a whole. Document-level comments are always ATTACHED and are not subject to re-anchoring.

A reply's scope is its thread's, not the document's, regardless of its own `anchor` value. Consumers MUST use `parent_comment_id`, not anchor nullity, to distinguish a reply from a document-level comment: a comment is document-level if and only if `parent_comment_id` is `null` **and** `anchor` is `null`.

A reply (a comment with non-`null` `parent_comment_id`) MUST have a `null` anchor. Since a reply has no anchor state of its own (Section 15.2), the value of its own `anchor` field carries no meaning beyond the ID preimage (Section 4.4); populating it with a copy of the thread root's anchor would make the reply's ID depend on the root's anchor state at creation time, which is mutable via re-anchoring. Implementations MUST reject a reply comment with a non-`null` anchor on push/pull.

---

# 16. Suggestions

## 16.1 Suggestion States

| State | Meaning |
|-------|---------|
| `pending` | Not yet reviewed |
| `accepted` | Applied to the document |
| `rejected` | Declined by the author |
| `not_applicable` | Cannot be applied (an overlapping suggestion was applied) |

## 16.2 Application Rules

- Implementations MUST NOT apply suggestions with STALE anchors, automatically or on request.
- A suggestion's `anchor.exact` MUST be the source text at `[start, end)` of the revision `anchor.rev` names, not rendered text: its replacement is spliced over that source span. A server accepting a new suggestion against a revision it holds SHOULD reject one whose `exact` differs.
- A suggestion's replacement is written for its anchored text, so re-anchoring (Section 14) MUST NOT move a pending suggestion onto changed text. When re-anchoring a pending suggestion, if the source span the algorithm selects differs from `A.exact` after both are passed through `normalize_ws` (Section 14.2b; whitespace runs, including leading and trailing ones, collapse to a single space but are not removed), the suggestion keeps its original anchor unchanged and its anchor state is **STALE**. It remains `pending`, so restoring the text re-attaches it on a later re-anchor; implementations MUST refuse to apply it while it is STALE. Moving the anchor instead would splice the replacement over an approximate range, leaving part of the edited text behind or silently reverting the edit.
- When applying a suggestion, implementations MUST check all other pending suggestions for anchor overlap. Overlapping suggestions MUST be marked `not_applicable`.
- Applying a suggestion modifies the working copy but does NOT auto-commit. The user MUST run `verso commit` separately.

---

# 17. Synchronization Model

Each local copy is a **replica**. Replicas store the full revision DAG, comments, suggestions, and sync cursors.

## 17.1 Push

```
verso push [<remote>]
```

| Condition | Result |
|-----------|--------|
| Remote HEAD is ancestor of local HEAD | Fast-forward push |
| Heads are equal | No-op |
| Local HEAD is ancestor of remote HEAD | Push rejected (pull first) |
| Diverged | Push rejected (pull and merge first) |

## 17.2 Pull

```
verso pull [<remote>]
```

Pull fetches revision objects, comments, and suggestions. If remote HEAD descends from local HEAD, fast-forward. If diverged, inform the user that a merge is required (do NOT auto-merge).

If the working copy has uncommitted changes at the time of pull, the implementation MUST still fetch and update HEAD, but MUST NOT overwrite the working copy. A warning MUST be printed: `warning: working copy has uncommitted changes (not updated)`.

After receiving new revisions, re-anchor all comments/suggestions to the new HEAD.

---

# 18. Wire Protocol

## 18.1 Discovery

Remote endpoints are configured in the `[remotes]` section of `.verso.<stem>/config.toml`:

```toml
[remotes]
origin = { url = "https://example.com", doc_id = "DOC_ID" }
```

The `url` field is the base server URL. The `doc_id` field is the server-assigned document identifier; it MAY be absent until after `verso share` or equivalent initial sync. The GraphQL endpoint is `{url}/graphql`.

## 18.2 GraphQL Schema

The wire protocol uses GraphQL over HTTP. All operations are sent as POST requests to the `/graphql` endpoint. All revision IDs are lowercase hex strings.

### Schema Overview

```graphql
scalar JSON

schema {
  query: QueryRoot
  mutation: MutationRoot
}

type QueryRoot {
  document(id: ID!): Document
}

type MutationRoot {
  createDocument(input: CreateDocumentInput!): CreateDocumentResult!
  push(id: ID!, input: PushInput!): PushResult!
  pull(id: ID!, input: PullInput!): PullResult!
}

type Document {
  id: ID!
  head: String!
  revisionCount: Int!
}

input CreateDocumentInput {
  initialHead: String!
  objects: [RevisionObjectInput!]!
  comments: [JSON]
  suggestions: [JSON]
  assetBlobs: [AssetBlobInput!]
}

input PushInput {
  newHead: String!
  objects: [RevisionObjectInput!]!
  comments: [JSON]
  suggestions: [JSON]
  assetBlobs: [AssetBlobInput!]
}

input PullInput {
  clientHead: String!
  have: [String!]
  haveAssetHashes: [String!]
  "Asset transfer scope: \"all\" (default), \"recent:<N>\", or \"head\" (Section 23.5)."
  assetsScope: String
}

input RevisionObjectInput {
  "The revision in verso's text storage format."
  revisionData: String!
  "Base64-encoded content blob."
  contentBlob: String!
}

input AssetBlobInput {
  "Lowercase hex SHA256 of the asset's contents."
  hash: String!
  size: Int!
  "Base64-encoded asset bytes."
  content: String!
}

type CreateDocumentResult {
  id: ID!
  head: String!
}

type PushResult {
  head: String!
  revisionCount: Int!
}

type PullResult {
  head: String!
  objects: [RevisionObjectOutput!]!
  comments: [JSON]!
  suggestions: [JSON]!
  assetBlobs: [AssetBlobOutput!]!
}

type RevisionObjectOutput {
  revisionData: String!
  contentBlob: String!
}

type AssetBlobOutput {
  hash: String!
  size: Int!
  content: String!
}
```

`haveAssetHashes` on `PullInput` lists asset blob hashes the client already holds, so the server's `PullResult.assetBlobs` omits them. There is no equivalent field on `PushInput`: `push` has no result-side `assetBlobs` for a server to trim, and v1.0 defines no query the client could use beforehand to learn which hashes the server already has, so a client-declared "what I have" on push would have no consumer. A pushing client MUST send `assetBlobs` for every new or changed asset referenced by the pushed revisions; the server MUST deduplicate by hash on receipt (an already-known hash is a no-op, not an error) rather than relying on the client to have skipped it. `assetBlobs` carries the binary content itself; the server MUST NOT merge asset blobs by path or by timestamp — blobs are immutable and content-addressed, so a hash either is or is not already present.

Subscriptions are reserved for future live editing sessions (Section 20).

### createDocument

Create a new shared document on the server. Used by `verso share` on first push.

```graphql
mutation CreateDocument($input: CreateDocumentInput!) {
  createDocument(input: $input) {
    id
    head
  }
}
```

The `initialHead` MUST reference a revision present in the provided `objects` array. The server validates each revision by recomputing its `rev_id` from the text storage format and rejects objects with mismatched IDs. If any object in `objects` has a non-empty asset list, `assetBlobs` MUST include every blob those lists reference; the server MUST verify each blob's SHA256 against its declared `hash` (Section 23.5 "Integrity") and reject the request — before assigning a document ID — if any required blob is missing or fails verification. This mirrors push's validation (see "push" below) so a document can never be created with a head whose required asset blobs were never uploaded. The server assigns a new document ID and returns it.

The client MUST save the server URL and returned `doc_id` in the `[remotes]` section of `.verso.<stem>/config.toml`.

### document (query)

Returns document metadata and current head. This serves as the equivalent of an info endpoint.

```graphql
query GetDocument($id: ID!) {
  document(id: $id) {
    id
    head
    revisionCount
  }
}
```

Returns `null` if the document does not exist.

### push

Push new revisions to the server. Only valid if the server's current head is an ancestor of `newHead` (fast-forward).

```graphql
mutation Push($id: ID!, $input: PushInput!) {
  push(id: $id, input: $input) {
    head
    revisionCount
  }
}
```

The server validates each revision object by recomputing its `rev_id` and verifying the fast-forward constraint. If `newHead` is not a descendant of the server's current head, the server MUST return a GraphQL error with a message indicating the push was rejected (not a fast-forward). For every asset entry newly introduced by the pushed revisions, `assetBlobs` MUST include the corresponding blob; the server MUST verify each blob's SHA256 against its declared `hash` and reject the push if any required blob is missing or fails verification (Section 23.5 "Integrity"). A blob whose hash the server already holds MAY be omitted by the client and MUST be treated as a no-op by the server if sent again.

Comments and suggestions are JSON values matching the schemas defined in Sections 4.2 and 4.3. They are appended to the server's stored set.

### pull

Pull revisions the client does not have.

```graphql
mutation Pull($id: ID!, $input: PullInput!) {
  pull(id: $id, input: $input) {
    head
    objects {
      revisionData
      contentBlob
    }
    comments
    suggestions
    assetBlobs {
      hash
      size
      content
    }
  }
}
```

The `have` array SHOULD contain all known revision IDs. The server returns all revisions reachable from its head that are not in the `have` set. Clients MUST validate each received revision by recomputing its `rev_id`.

`assetsScope` selects which asset blobs `assetBlobs` includes, per Section 23.5's `--assets <mode>`: `"all"` (default, or if omitted) returns every blob the returned revisions reference that is not already listed in `haveAssetHashes`; `"recent:<N>"` and `"head"` narrow that set identically to the corresponding CLI mode. `haveAssetHashes` applies within whatever scope `assetsScope` selects — it never causes the server to return blobs outside that scope. Clients MUST verify each received blob's SHA256 against its declared `hash` before writing it to the local cache (Section 23.5 "Integrity").

## 18.3 Transport Requirements

1. HTTPS MUST be used for the built-in default server and for any URL the implementation did not get from the user. Implementations MAY accept an `http://` URL the user gives explicitly (for example, a local development server). Implementations MUST NOT fall back to plaintext HTTP on their own.
2. Implementations SHOULD support HTTP/2.
3. All GraphQL operations MUST be sent as HTTP POST requests with `Content-Type: application/json`. The request body MUST be a JSON object with `query` (string) and optionally `variables` (object) fields.
4. Payloads larger than 1 MB SHOULD use gzip compression (`Content-Encoding: gzip`).
5. Implementations SHOULD set timeouts: 60s for queries, 300s for mutations.
6. Implementations SHOULD retry transient failures (5xx, timeouts) with exponential backoff, up to 3 retries.
7. GraphQL errors (non-2xx status or `errors` array in response) MUST be surfaced to the user. For push rejections, the error message indicates whether the failure is due to a non-fast-forward or other validation error.

---

# 19. Comment Synchronization

## 19.1 Field-Level Merge

Sync uses **last-writer-wins (LWW)** per field, keyed by `last_modified`:

| Field | Strategy |
|-------|----------|
| `status`, `resolved_at`, `resolved_by` | LWW by `last_modified` |
| `body` | Immutable after creation. Edits expressed as reply comments. |
| `anchor` | Not synced. Re-computed locally per replica based on local HEAD. |

## 19.2 Sync Operations

1. **New objects:** If an ID from a remote is not present locally, add it.
2. **Updated objects:** Compare `last_modified` per LWW field. Later timestamp wins. Equal timestamps: lexicographically larger value wins.
3. **Deleted objects:** Tombstone with `"status": "deleted"` and `deleted_at`. Tombstones MUST be retained for at least 90 days.

## 19.3 Sync Order

Sync MUST proceed in this order:

1. Push/pull revision objects first.
2. Sync comments and suggestions.
3. Re-anchor all comments/suggestions to the new local HEAD.

This ordering is REQUIRED. Implementations MUST NOT interleave revision sync with comment sync.

---

# 20. Live Editing Sessions

Live editing sessions allow real-time collaborative editing via a hosted service.

## 20.1 Session Model

- Created by the hosted service (the "host").
- Starts from a base revision: `session_base = <rev_id>`.
- Has a unique `session_id` (UUID v4).
- Internal editing protocol (CRDT, OT) is NOT specified by verso.
- Produces periodic **checkpoints**: materialized revisions committed to the DAG.

## 20.2 Session Lifecycle

### Open
Host creates session, records `session_id` and `session_base`. The `session_base` MUST be an existing revision.

### Active
Participants edit collaboratively. Internal state is opaque to verso.

### Checkpoint
Host materializes current state as a new revision:

- First checkpoint: `parents = [session_base]`
- Subsequent checkpoints: `parents = [last_checkpoint]`
- All checkpoints MUST include: `materialized_from_session = "<session_id>"` and `contributor = "session:<session_id>"` (a reserved identity per Section 5.5)

Checkpoints SHOULD be created every 5 minutes or every 50 edits, whichever comes first.

### Close
Final checkpoint created. Session marked `"status": "closed"`. No further edits accepted.

## 20.3 Concurrent Push During Session

If a push arrives while a session is active:

1. The pushed revision MUST be added to the DAG immediately.
2. The session continues from its current base.
3. At the next checkpoint, if the pushed revision is not an ancestor of the session base, a merge is required.
4. The host SHOULD auto-merge and rebase the session onto the result. Merges always produce clean output (Section 8.3.5); the number of LWW-resolved edits MUST be reported to the session participant.

## 20.4 Session Metadata

Sessions are tracked in `.verso.<stem>/sessions.jsonl` (created on first session use, not at `verso new`):

```json
{
  "session_id": "<uuid>",
  "base_rev": "<rev_id>",
  "status": "active",
  "opened_at": "<ISO8601>",
  "closed_at": null,
  "checkpoints": ["<rev_id_1>"],
  "host_url": "https://..."
}
```

Implementations MUST append new records (append-only). When a session closes, a new line with `"status": "closed"` is appended. Readers MUST use the last record for a given `session_id`.

---

# 21. Authorization

Verso v1.0 uses a minimal authorization model. The hosted service is responsible for access control.

## 21.1 Access Levels

| Level | Description |
|-------|-------------|
| **Read** | Retrieve revisions, comments, suggestions |
| **Comment** | Create/modify comments and suggestions. Implies Read. |
| **Write** | Push revisions, resolve comments, apply suggestions, open sessions. Implies Comment. |

## 21.2 Operations and Required Access

| Operation | Required Access |
|-----------|----------------|
| Pull revisions | Read |
| Push revisions | Write |
| Create/modify comments | Comment |
| Create/modify suggestions | Comment |
| Resolve comments | Write |
| Apply suggestions | Write |
| Open live session | Write |
| Join live session | Configurable (Read or Write) |
| Fetch asset blob (Section 23.5) | Read |

## 21.3 Mechanism

- Bearer tokens via `Authorization: Bearer <token>` header.
- Token format/issuance is outside scope.
- Invalid or missing tokens MUST result in a GraphQL error (or HTTP 401 if rejected at the transport layer before reaching the GraphQL endpoint). Insufficient access MUST result in a GraphQL error describing the required access level.
- Local-only usage requires no authorization.

---

# 22. Portable Bundle Format

## 22.1 Overview

A `.verso` bundle file is a portable, self-contained archive for sharing a document via email, file transfer, or any binary-capable channel. The bundle contains the complete store; the working copy is reconstructed from the HEAD content blob on unpack.

- **File extension:** `.verso`
- **MIME type:** `application/x-verso-bundle`
- **Encoding:** tar archive compressed with zstd

## 22.2 Archive Structure

A `.verso` bundle MUST be a zstd-compressed tar archive. The archive contains the store contents laid out flat (no outer directory wrapper):

```
manifest.json
config.toml
HEAD
objects/
  <sha256>
  ...
comments.jsonl
contributors.jsonl
asset-blobs/             # Optional, if assets are tracked (Section 23)
  <sha256>
  ...
```

`manifest.json` MUST be the first entry. `contributors.jsonl` MUST be included; on unpack, contributors are merged as union by ID (Section 5.1.4).

Object entries and asset-blob entries SHOULD be written in sorted order (by filename) for deterministic archive layout.

## 22.3 Manifest

```json
{
  "format": "verso-bundle",
  "format_version": "1.1",
  "created_at": "<ISO8601_UTC>",
  "head": "<rev_id>",
  "root": null,
  "revision_count": 42,
  "partial": false
}
```

| Field | Type | Description |
|-------|------|-------------|
| `format` | string | MUST be `"verso-bundle"` |
| `format_version` | string | Bundle format version. MUST be `"1.1"` for tar+zstd bundles. |
| `created_at` | string | ISO 8601 UTC timestamp (wall-clock time) |
| `head` | string | HEAD revision ID at bundle time |
| `root` | string/null | Oldest included revision for partial bundles; `null` for full |
| `revision_count` | integer | Number of revision objects |
| `partial` | boolean | `true` for partial DAG bundles |

Implementations MUST reject bundles with an unsupported major version and SHOULD accept higher minor versions within the same major version.

Because `created_at` uses wall-clock time, bundles of the same document are not byte-identical across runs.

## 22.4 Full vs. Partial Bundles

- **Full bundle:** Entire DAG from root to HEAD. `partial = false`, `root = null`.
- **Partial bundle:** Subset of DAG. `partial = true`, `root = <oldest_included_rev>`. Recipient MUST already possess the root's parents.

## 22.5 Bundle Creation (`verso pack`)

`verso pack <stem>.md` creates `<stem>.verso` in the same directory as the working copy:

1. Compare the working copy against the HEAD content blob. If they differ, warn: _"uncommitted changes — commit first or use --force"_ and abort unless `--force` is given.
2. Determine the asset transfer scope (`--assets <mode>`, default `all`; Section 23.6) and verify that every asset blob required by that scope — at minimum, every blob referenced by HEAD's asset list — is present in `asset-blobs/`. Abort if any required blob is missing.
3. Open a temporary output file and begin writing a zstd-compressed tar stream.
4. Write `manifest.json` as the first tar entry (constructed in memory — MUST NOT be written to `.verso.<stem>/`).
5. Stream the remaining contents of `.verso.<stem>/` as subsequent tar entries, restricting `asset-blobs/` to the blobs selected by the transfer scope in step 2 rather than the full local cache.
6. Finalize the stream, then atomically rename the temporary file to `<stem>.verso`.

`verso pack` is non-destructive. It does not remove the store or working copy. On any error before the rename, the temporary file MUST be deleted and any existing `<stem>.verso` MUST be left intact.

## 22.6 Bundle Unpack (`verso unpack`)

`verso unpack <stem>.verso` restores the document to unpacked form in the same directory:

1. Validate manifest format and version.
2. Determine the stem from the bundle filename by stripping only the trailing `.verso` suffix (e.g., `foo.bar.verso` → stem `foo.bar`).
3. Refuse to extract if `.verso.<stem>/` already exists. Implementations MUST abort unless `--force` is given, in which case the existing store is replaced entirely.
4. Extract archive contents into `.verso.<stem>/`.
5. Verify integrity: all object hashes MUST match their filenames, and this applies to `asset-blobs/` entries as well as `objects/` — every asset blob's SHA256 MUST match its archive filename, regardless of whether it is referenced by the restored HEAD revision. Revision objects MUST have valid `rev_id` values and all referenced content blobs MUST be present. If any check fails, implementations MUST abort, remove the partially extracted `.verso.<stem>/`, and leave any pre-existing `<stem>.md` untouched.
6. Check out the HEAD content blob to `<stem>.md`. If `<stem>.md` already exists and differs from the HEAD blob, warn but do not overwrite — the working copy is intentionally preserved. This applies even under `--force`; `--force` replaces the store only, not the working copy.
7. Restore asset working copies from `asset-blobs/` according to the HEAD revision's asset list (Section 23). If an asset working copy already exists, apply the same "warn but do not overwrite" rule as the working copy.

## 22.7 Packed-Mode Operation

The CLI MAY operate directly on a `.verso` bundle without unpacking to disk. When a `.verso` file is given as the target of any command, implementations SHOULD transparently unpack to a temporary directory, execute the operation, and repack atomically. The user need not manage the unpacked form.

This enables workflows where the bundle is the primary working artifact — for example, LLM-assisted editing or programmatic document manipulation via CLI.

---

# 23. Assets

verso documents MAY reference binary assets such as images, diagrams, and other files. Assets are stored as plain files in one or more configured directories alongside the working copy. Asset metadata is embedded directly in revision objects, so the complete state of a document — text and assets — is captured atomically in every revision. Asset blobs are cached in the store, content-addressed by hash, and retained indefinitely (see Appendix F, "Why assets are versioned").

## 23.1 Directory Layout

```
notes.md
assets/
  diagram.png
  photo.jpg
.verso.notes/
  asset-blobs/
    a1b2c3...        # content-addressed blob for current diagram.png
    f6e5d4...        # content-addressed blob for current photo.jpg
    0011aa...        # blob for a previous version of diagram.png (retained)
  ...
```

Asset working copies live in one or more directories given by `[document] assets_dirs` in `config.toml` — a list, defaulting to `["assets"]` — each resolved relative to the working copy file's location. Implementations MUST NOT store asset working copies inside `.verso.<stem>/`. Asset paths MUST NOT contain `..` segments or absolute paths.

The singular `assets_dir` string key is accepted as a deprecated alias equivalent to a one-element `assets_dirs` list, so stores created before this field existed keep working. `verso migrate` SHOULD rewrite it to `assets_dirs`.

If a `config.toml` sets **both** `assets_dir` and `assets_dirs`, implementations MUST reject the configuration with an error naming both keys, rather than silently preferring one. Because which key wins determines which references the commit scanner treats as assets, and that set feeds directly into the revision ID preimage (Section 4.1.1), letting precedence vary by implementation would let two conformant implementations compute different `rev_id`s from the same working copy and config. `verso migrate` MUST refuse to run (rather than guess) when both keys are already present, and instead report the conflict for the user to resolve by hand.

Multiple documents in the same directory MAY share an assets directory — this is in fact the default, since every document defaults to `["assets"]`. Each document maintains its own blob cache in its own store and tracks only the assets its own Markdown references; implementations MUST NOT treat the contents of an assets directory as belonging to any single document.

### `assets_dirs` scopes reference scanning; recorded paths are authoritative afterward

`assets_dirs` tells the reference scanner (Section 23.3) which working-copy references to treat as assets. Two operations run that scanner: `verso commit`, and `verso status` when classifying working-copy references that are not yet in the head revision's asset list (Section 23.7's **new** and **missing** categories — a path can't be checked against an asset list it isn't in yet). No other operation reads `assets_dirs`. Once a revision records an asset entry, the recorded `path` is authoritative for every operation downstream of that revision — unpack restoration, bundle contents, the HTTP serve route, and status's **modified**/**de-referenced** categories all resolve through the revision's own asset list (Section 23.2), never through config.

This is what makes the key safe to change. Recorded paths carry their directory prefix and sit inside the revision ID preimage (Section 4.1.1), so they are immutable by construction. If config were consulted downstream of commit, renaming `assets` to `media` would leave every past revision pointing at a directory the implementation no longer believes in — an unresolvable divergence, since the paths cannot be rewritten without changing every revision ID. Because config is read only by the scanner (at commit, and at status for not-yet-tracked references), a change to `assets_dirs` affects future commits and future status runs only; older revisions keep restoring, packing, and serving exactly where they always did.

Recorded paths MUST retain their directory prefix (e.g. `assets/diagram.png`, not `diagram.png`). The prefix is what lets a path disambiguate between multiple configured directories and what lets unpack place a file without consulting config.

## 23.2 Revision Metadata

Each revision object includes an `assets` field: a list of asset entries describing every asset referenced at that revision, sorted lexicographically (byte-wise ascending) by `path`. Each `path` MUST appear at most once in the list; a Markdown file that references the same asset more than once (e.g. the same image embedded twice) MUST still produce exactly one entry for that path, so that revision IDs do not depend on how many times a path happens to be referenced.

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `path` | string | Yes | Path from the document root, including its directory prefix (e.g., `"assets/diagram.png"`). MUST NOT contain `..` segments, an absolute path, a `:` character, or a line break (`LF`/`CR`) — see Section 23.9. |
| `hash` | string | Yes | Lowercase hex SHA256 of the file contents |
| `size` | integer | Yes | File size in bytes, serialized as unsigned base-10 with no leading zeros (`0` for an empty file) wherever the entry is rendered as text — the preimage and storage-format lines (Section 4.1.1, Section 4.1.2) share this encoding, so `24` and `024` MUST NOT both be accepted as representing the same value. |

There is no `updated_at` field. Ordering comes from the revision's own `created_at`; a per-entry timestamp would be an artifact of the superseded last-writer-wins model, and hashing one would make two identical commits produce different revision IDs (see Appendix F, "Why the asset list is in the revision ID preimage", and F.6).

Example revision (storage format):

```
verso-rev-v1
parent:def5678...
contributor:c7a3f9b2e1d04f6a
message:Updated conclusions with new diagram
content-hash:abc123...
asset:assets/diagram.png:a1b2c3...:24680
asset:assets/photo.jpg:f6e5d4...:102400
created-at:2026-03-10T14:30:00Z
---
<content blob>
```

Asset lines appear after `content-hash:` and before `created-at:`, sorted lexicographically by path. See Section 4.1.1 for the precise hash preimage rules, including the no-assets case, and Section 4.1.2 for the storage format.

## 23.3 Auto-Detection on Commit

`verso commit` MUST scan the **canonicalized** Markdown content (Section 3) that will become the revision's content blob — not the raw working-copy bytes — for inline media references pointing to paths under the configured `assets_dirs`. Scanning before canonicalization can record a path that Unicode-normalizes differently than the committed content (e.g. an NFC/NFD difference introduced by §3.7), producing an asset entry whose `path` does not byte-match the reference the committed Markdown actually contains, which then fails to resolve on restoration or HTTP serving.

The governing principle is **renderability, not intent**: a form is tracked only if it causes the referenced file to be rendered inline as part of the document, since that is what makes a mismatched or missing file break the format's byte-identical-rendering guarantee (Appendix F.11). A bare link merely mentions a path — the document renders identically whether the target exists, is absent, or changes — so it is not tracked. The following forms are recognized, each with an optional `./` prefix, and the set is extensible by this rule rather than by an exhaustive list:

- Markdown image syntax: `![...](<dir>/...)`
- HTML media tags: `<img>`, `<video>`, `<audio>`, `<source>`, via `src="<dir>/...">`, single or double quotes

where `<dir>` ranges over the configured `assets_dirs` list, not a hardcoded literal. Markdown link syntax (`[...](<dir>/...)`) is deliberately excluded: it does not render the target inline.

For each distinct referenced path (Section 23.2 — repeats of the same path collapse to one entry):

1. If the path exists as a file under a configured assets directory: compute the SHA256 hash of the file contents, write the blob to `asset-blobs/<hash>` if not already present, and record the path, hash, and size as an asset entry on the new revision.
2. If the path does not exist on disk: implementations SHOULD warn but MUST NOT fail the commit. If the HEAD revision's asset list already has an entry for this path, that entry MUST be carried forward unchanged into the new revision's asset list — a file that is transiently missing but still referenced is not a de-reference (Section 23.7's **missing** category exists precisely to describe this state without altering history). If HEAD has no entry for this path either (the asset was never successfully tracked), the new revision simply has no entry for it, the same as any other never-committed asset.

The asset list is **derived** from the references in the committed content. It is not a manifest the user curates; there is no `verso asset add` or `verso asset rm`.

### Warning on Untracked Image References

A reference outside every configured `assets_dirs` produces no asset entry and no signal from the scan above — it is not merely untracked, it is invisible, since the recognized-forms regexes are anchored on `<dir>` and never match a path outside the configured list. To surface this, `verso commit` SHOULD additionally scan the canonicalized content for **image** references — `![...](...)` and `<img ... src="...">` only, not the link form — whose target is a relative local path, independent of `assets_dirs`. For each such path that is not already recorded by the scan above, has at least one directory component, is not an absolute URL or data URI (anything with a URI scheme, e.g. `https:`, `mailto:`, `data:`), is not fragment-only (`#heading`), passes the path constraints of Section 23.9, and exists as a file on disk, implementations SHOULD warn, e.g.:

```
warning: image 'images/screenshot.png' is not in a tracked assets directory
  add "images" to [document] assets_dirs to track it
```

This warning MUST NOT fail the commit, consistent with the missing-asset warning above. It MUST NOT be produced for a path that also triggers the missing-asset warning (nonexistent files are that warning's concern, not this one) — the two are mutually exclusive per path. It applies only to images: a plain link (`[...](...)`) to a path outside `assets_dirs` is a deliberate cross-reference in a format built for doc-to-doc links (Section F.9) and MUST NOT produce this warning. A path with no directory component (an image referenced alongside the document itself, e.g. `![x](screenshot.png)`) MUST NOT produce this warning either — there is no directory to name in the suggested fix, so "not in a tracked assets directory" would misdescribe the situation.

### De-referenced Assets

When a commit removes the last reference to an asset, the new revision's asset list simply omits it. This is non-destructive: the prior revision's list still names the asset, and its blob is retained, so it remains recoverable through history.

`verso commit` MUST NOT report this de-referencing; `verso status` reports it instead (see Section 23.7).

## 23.4 Versioning

Assets have full revision history, derived rather than separately stored: because every revision snapshots its complete asset list, history comes from walking the revision DAG — no separate log file is needed.

`verso log` SHOULD display asset changes inline with revision history when assets have changed, using `+` (added), `-` (removed), and `~` (modified — same path, different hash) indicators. `verso diff rev1 rev2` SHOULD report asset differences alongside text diffs using the same indicators.

If the Markdown content has not changed but referenced assets have (new, modified, or removed), `verso commit` MUST still create a new revision: `content-hash` is unchanged, but the `asset:` lines differ, producing a new revision ID.

## 23.5 Synchronization Protocol

Assets travel with revisions. During push/pull:

1. Push/pull revision objects (which include asset metadata).
2. Transfer asset blobs the receiver does not already have (see "Transfer Scope" below).
3. Sync comments and suggestions.
4. Re-anchor all comments/suggestions to the new local HEAD.

Asset blobs are stored locally in `.verso.<stem>/asset-blobs/<hash>`, keyed by the lowercase hex SHA256 of the file contents, and are retained indefinitely absent explicit pruning (`verso gc --assets`).

**Transfer scope.** By default, sync transfers **all** blobs the receiver lacks, not merely those referenced by the new head, so a recipient can check out any revision in the document's history and see its assets as they were. On pull, the protocol MUST support a `have_asset_hashes` field listing hashes the client already holds, so the server skips blobs already present in its response; this is independent of transfer scope and applies at every scope level. Push has no equivalent negotiation in v1.0 (see "API" below) — a pushing client sends every blob its own new/changed asset entries require, and the server deduplicates by hash on receipt.

An explicit `--assets <mode>` option MAY narrow the scope:

| Mode | Meaning |
|------|---------|
| `all` | Default. Every blob the receiver lacks. |
| `recent:<N>` | Blobs referenced by the N revisions nearest HEAD in the revision graph, by breadth-first distance following parent edges. |
| `head` | Only blobs referenced by the new head. |

`head` produces a transfer whose history is present but not viewable; implementations SHOULD say so when it is used.

`recent:<N>` MUST select exactly N revisions (or all revisions, if fewer than N exist), even when more revisions share the cutoff distance — as is common immediately after a merge, where both parents sit at the same BFS depth. When distance alone does not narrow the set to exactly N, implementations MUST break ties by **lexicographically smaller** `rev_id`, taken over revisions at the cutoff distance in ascending order until N is reached. This is the same tiebreak convention used elsewhere in the spec (Section 8.3.5, Section F.7) and ensures two replicas computing `recent:<N>` for the same DAG select the identical blob set.

**Integrity.** Whichever side receives an asset blob — a server receiving `assetBlobs` on `createDocument` or `push`, or a client receiving `assetBlobs` on `pull` — MUST compute the SHA256 of the decoded bytes and reject the blob if it does not match the declared `hash`, and MUST reject the blob if the decoded byte length does not match the declared `size`. A receiver MUST NOT write a blob to its cache before this check passes. This is the sync-time analog of the checks Section 22.5/22.6 already require for bundles: without it, a corrupt or malicious sender could poison the content-addressed cache under a hash the receiver will later trust without re-verification.

**Merge.** Blobs are immutable and content-addressed; the server and client MUST NOT merge assets by path or by last-writer-wins-by-timestamp. A 3-way merge of asset lists mirrors revision merge:

- Both sides unchanged: keep as-is.
- One side changed, the other didn't: take the changed side.
- Both sides changed the same path to the same hash: no conflict.
- Both sides changed the same path to different hashes: conflict. Resolve exactly as Section 8.3.5 defines for text: canonicalize each parent's `created_at` (earliest value seen for that `rev_id`), then the entry from the parent with the **later** canonical timestamp wins; if the timestamps are equal, the entry from the parent with the **lexicographically smaller** `rev_id` wins. Report the conflict to the user, as for text LWW resolutions.
- One side removed a path, the other didn't change it: accept the removal.
- One side removed a path, the other modified it: conflict. Report to the user; default to keeping the modified version.

The *set of paths* in a merge revision's asset list comes from scanning the merged Markdown, exactly as for an ordinary commit (Section 23.3) — derivation is authoritative for membership. The list-merge rules above resolve only which *hash* a path takes when both sides changed it. A path that survives list merge but is absent from the merged text is not carried forward.

**API.** `createDocument`, push, and pull all gain a field for binary content (hash, size, base64-encoded bytes) — `createDocument` and push so the server can validate and store the blobs a new head or new revisions require, pull so the server can return them. Pull additionally gains a `have_asset_hashes`-style negotiation field so the server can omit blobs the client already has, and a transfer-scope field mapping to the `--assets <mode>` table above; push and `createDocument` have no such fields, since neither response carries blobs for the client to trim, and v1.0 defines no query a client could use beforehand to learn which hashes the server already holds. See Section 18.2 for the GraphQL schema (`assetBlobs`, `haveAssetHashes`, `assetsScope`).

**Push negotiation is a deferred scope decision, not an oversight.** A pushing client therefore re-uploads any blob the server already holds — the server deduplicates by hash on receipt, so this costs bandwidth, not correctness, but it is a real inefficiency, not a free simplification. It is the same inefficiency the pre-#495 model had (unchanged blobs re-sent on every push), reappearing here in the replacement rather than being solved by it, and it works against any future tightening of the server's request-size limit, since a redundant `assetBlobs` payload inflates exactly the request bodies such a limit would constrain. v1.0 accepts this cost because closing it needs either a client-side "what does the server have" query before push, or a hashes-held field on `PushResult` the client can cache for next time — both are additive, backward-compatible extensions, not changes to what is specified here, so they are left to a follow-up rather than blocking this spec fix.

**HTTP serving.** A hosted document's assets MUST be reachable over HTTP. A request path is looked up in the **head revision's own asset list** to obtain a blob hash; a path absent from that list is a 404. The server does not consult `assets_dirs` — the asset list is an exact allowlist for the revision, so a lookup miss is the whole access-control check.

## 23.6 Bundle Format

When packing a `.verso` bundle (Section 22), `asset-blobs/` MUST be included in the archive if any assets are tracked (see Section 22.2 for the full archive structure). Asset working copies are NOT archived; they are reconstructed on unpack from the blob cache, the same way `<stem>.md` is reconstructed from the head content blob.

`verso pack` accepts the same `--assets <mode>` option as sync (Section 23.5), applied to the local blob cache rather than to a receiver: `all` (default) includes every locally cached blob, `recent:<N>` includes blobs referenced by the N revisions nearest HEAD (with the same lexicographic-`rev_id` tiebreak defined in Section 23.5), and `head` includes only blobs referenced by the head revision. Implementations MUST verify that every blob referenced by every revision within the selected scope is present in `asset-blobs/` before writing, and abort otherwise (Section 22.5 step 2 applies the scope filter, not only HEAD's blobs). A cache thinned by `--assets head` or by garbage collection MUST cause `pack` to abort — under any mode other than `head` — rather than silently produce a bundle that omits blobs its own manifest claims to include.

On unpack, every blob in the archive's `asset-blobs/` MUST have its SHA256 verified against its archive filename before being merged into the local cache; implementations MUST reject the archive if any blob fails this check, whether or not that blob is referenced by the restored HEAD revision. This applies uniformly to every blob in the archive, not only the ones HEAD's asset list restores to disk — an unreferenced or historical blob that fails verification would otherwise poison the content-addressed cache under a hash a later checkout would trust without re-checking. Blobs that pass verification are merged without overwriting existing entries (identical hashes mean identical bytes). Asset working copies are then restored from the cache according to the head revision's asset list (Section 22.6 step 7); each restored file's hash MUST be verified against its list entry a second time at restoration, and implementations MUST abort and clean up on mismatch.

## 23.7 Status Reporting

`verso status` MUST report asset state in the following categories, each defined against the **head revision's own asset list**, never against a directory listing of `assets_dirs`:

| Category | Definition |
|----------|------------|
| **new** | Referenced in the working copy Markdown, present on disk, not in the head revision's asset list |
| **modified** | In the head revision's asset list, on-disk hash differs |
| **de-referenced** | In the head revision's asset list, no longer referenced by the working copy Markdown |
| **missing** | Referenced in the working copy Markdown, absent from disk |

Because multiple documents commonly share an assets directory (Section 23.1), a disk-scan definition would attribute one document's files to another; defining every category against the revision's own asset list avoids this.

## 23.8 Garbage Collection

`verso gc` SHOULD support pruning old asset blobs to reclaim disk space:

- `verso gc --assets` — remove all blobs not referenced by HEAD. This makes historical asset recovery impossible.
- `verso gc --assets --keep-recent <N>` — retain blobs referenced by the N revisions nearest HEAD, selected as defined for `recent:<N>` in Section 23.5 (breadth-first distance from HEAD, lexicographic `rev_id` tiebreak).

Implementations MUST warn the user before deleting blobs and report the space reclaimed. Garbage collection is always opt-in; blobs are never pruned automatically.

## 23.9 Constraints

- Assets MUST reside under a configured assets directory. Subdirectories are permitted (e.g., `assets/figures/fig1.png`).
- Implementations MUST NOT allow paths containing `..` segments, absolute paths, the `:` character, or a line break (`LF`, `U+000A`, or `CR`, `U+000D`), on commit, in a sync payload, in a bundle, or on an HTTP request. The `:` restriction keeps `path` unambiguous as the first field of the `asset:<path>:<hash>:<size>` preimage and storage-format line (Section 4.1.1). The line-break restriction exists for the same reason: both characters are legal in filenames on Unix, but the preimage and storage format are LF-delimited line-oriented text (Section 4.1.1, Section 4.1.2), so an unescaped line break in `path` would inject extra lines into the format or make the revision unparsable. At commit time a reference MUST additionally resolve inside one of the configured `assets_dirs`; afterward the recorded asset list is the allowlist and no directory test is needed.
- Asset hashing operates on bytes. File I/O belongs in the CLI, not in `verso-core`, which is kept free of filesystem access so it continues to compile for `wasm32-unknown-unknown`.
- There is no maximum individual asset size defined here, but implementations MAY impose limits and SHOULD document them.
- Asset metadata is part of the revision object. Asset binary content is stored separately, content-addressed by hash, and is NOT included in `.verso.<stem>/objects/`.

---

# 24. Edge Cases and Invariants

## 24.1 Document Invariants

1. **Empty documents.** A root revision with empty content is valid.
2. **Self-referencing parents.** `rev_id` MUST NOT appear in `parents`. Reject on detection.
3. **Duplicate parents.** MUST NOT have duplicate `parents[]` entries. Reject on detection.
4. **Maximum parents.** At most 2 parents. N-way merges use sequential pairwise merges (Section 10).

## 24.2 Comment/Suggestion Edge Cases

5. **Overlapping anchors.** Multiple comments MAY anchor to overlapping ranges. Each is re-anchored independently.
6. **Nested anchors.** A suggestion MAY exist within a comment's range. They are independent.
7. **Anchoring after LWW resolution.** If an anchor's text was replaced by LWW during merge, re-anchoring may fail and the anchor becomes ORPHANED. The original text remains accessible in the losing parent revision.
8. **Overlapping suggestions.** Applying one MUST mark overlapping pending suggestions as `not_applicable`.
9. **Document-level comments.** A comment is document-level if and only if `parent_comment_id` is `null` **and** `anchor` is `null` (Section 15.3). Always ATTACHED.

## 24.3 Sync Edge Cases

10. **Disjoint histories.** No common ancestor → merge base is empty document. Implementations SHOULD warn.
11. **Concurrent pushes.** Server MUST serialize pushes. Losers get a GraphQL error indicating a non-fast-forward rejection.
12. **Large documents.** Implementations SHOULD warn if content exceeds 10 MB.

---

# 25. CLI Reference

## 25.1 Invocation

```
verso [global-options] <command> [command-options] [arguments]
```

If no command is given, print usage and exit with code 2.

## 25.2 Global Options

| Option | Description |
|--------|-------------|
| `--verbose` | Verbose output to stderr |
| `--quiet` | Suppress non-error output |
| `--version` | Print `verso <semver>` and exit |
| `--help` | Print help and exit |

`--verbose` and `--quiet` are mutually exclusive (exit code 2 if both given).

## 25.3 Commands

### `verso new <stem>`

Create a new verso document. Creates `<stem>.md` (if it does not already exist) and `.verso.<stem>/` in the current directory. If the argument ends in `.md`, the extension is stripped before deriving the stem — `verso new notes` and `verso new notes.md` are equivalent.

- `verso new notes` → creates `notes.md` + `.verso.notes/`
- `verso new notes.md` → same as above
- `verso new meeting-2026` → creates `meeting-2026.md` + `.verso.meeting-2026/`

**Output:** `Created verso document: <stem>.md`
**Errors:** `.verso.<stem>/` exists → `error: already initialized` (exit 1). Argument has a non-`.md` extension → `error: unsupported file type` (exit 2).

### `verso commit <stem>.md -m <message>`

Create a new revision from the working copy. Canonicalize, compare with HEAD, create revision if different.

**Output:** `[<rev_id_short>] <message>` or `no changes`
**Errors:** No `.verso.<stem>/` → exit 1. No message → exit 2.

### `verso status <stem>.md`

Show current revision, working copy state, comment/suggestion counts.

**Output:**
```
On revision: <rev_id_short>
Contributor: <name> <<email>>
Message: <last_commit_message>

Working copy: <modified|clean>
Comments: <N> active, <N> resolved
Suggestions: <N> pending, <N> applied
```

### `verso log [--limit <n>] [--oneline]`

Walk DAG from HEAD in reverse topological order. Revisions at the same topological depth MUST be ordered by `rev_id` descending (lexicographic).

**Default output:** Full revision blocks with metadata.
**`--oneline`:** `<rev_id_short> <message>` per line.

### `verso diff [<rev_a>] [<rev_b>]`

No args: HEAD vs working copy. One arg: `<rev_a>` vs working copy. Two args: `<rev_a>` vs `<rev_b>`.

Output in unified diff format with 3 lines of context.

### `verso show <rev_id>`

Display revision metadata and content. Accepts abbreviated IDs (minimum 8 hex chars).

### `verso share <stem>.md [<server>] [--server <server>] [--remote <name>] [--yes]`

Push if needed, then return a shareable URL from the remote. `<server>` is a URL or a `[servers]` name from the global config (Section 5.3).

`--remote` names the remote to share through (default: `origin`). The value MUST match `[a-zA-Z0-9_-]+` (Section 6.3, "Remotes in `config.toml`"); implementations MUST reject anything else, including URLs, rather than treat it as an unconfigured remote. The positional `<server>` and `--server` both name the server explicitly; implementations MUST reject a command that gives both. A value without `://` is a `[servers]` name (Section 5.3). A positional URL MUST start with `http://` or `https://` and MAY be any URL on the server, such as a document URL; only its scheme, host, and port are used. `--server` is used as given, so name a server mounted under a path (e.g. `https://host/verso`) with `--server`.

**Already shared.** If the remote is configured with a `doc_id`, `verso share` pushes to it (as `verso push`) instead of creating a new document. If an explicit server (`<server>` or `--server`) names a different server from the remote's `url`, implementations MUST fail without pushing, rather than ignore the requested server. Servers are compared by scheme, host (case-insensitive), port (the scheme's default port if none is given), and path (ignoring a trailing `/`); two URLs that agree on all four name the same server.

**Server resolution.** For a remote with no `doc_id` (absent or empty), `verso share` creates a new document (`createDocument`, Section 18.2) on the first of:

1. An explicit server (`<server>` or `--server`).
2. The remote's configured `url`.
3. The `VERSO_SERVER` environment variable, unless empty or only whitespace.
4. The global config's `default_server` (Section 5.3), unless empty.
5. The built-in default server, `https://vso.pub`.

This is the order in Section 25.7.

Before uploading, implementations SHOULD print the resolved server and the rule that selected it (e.g. `Server: https://vso.pub (built-in default)`) to stderr, unless `--quiet` is given.

**Confirmation for the default server.** Sharing makes a document readable by anyone with the URL, so publishing to a default server (rule 4 or 5) when nothing more specific selected one MUST NOT happen silently:

- With `--yes` (`-y`), implementations MUST proceed without asking.
- Otherwise, if stdin and stderr are both terminals, implementations MUST ask for confirmation naming the server (e.g. `Publish <stem>.md publicly to https://vso.pub? [y/N]`) and proceed only on an affirmative answer (`y` or `yes`, case-insensitive). Any other answer, including an empty one, declines.
- Otherwise (stdin or stderr is not a terminal), implementations MUST fail with an error that names `--yes` and `--server`.

Servers chosen by rules 1–3 are explicit choices and MUST NOT prompt. `--quiet` MUST NOT skip the confirmation. A declined or failed confirmation MUST exit with a non-zero status, MUST upload nothing, and MUST NOT write or change remote configuration.

After the document is created, implementations MUST record the server URL and returned `doc_id` in the remote (Section 6.3). If the remote already existed without a `doc_id`, its `url` is replaced by the server the document was created on.

### `verso push [<remote>] [--assets <all|recent:N|head>]`

Push local revisions to remote (default: `origin`). Query server head, send missing objects. `--assets` narrows asset blob transfer scope (default `all`; see Section 23.5).

**Output:** `Pushed <N> revision(s) to <remote>`
**Errors:** Behind → `push rejected: local is behind remote (pull first)`. Diverged → `push rejected: histories have diverged (pull and merge first)`.

### `verso pull [<remote>] [--assets <all|recent:N|head>]`

Pull revisions from remote. Fast-forward if possible. If diverged, print merge instructions. `--assets` narrows asset blob transfer scope (default `all`; see Section 23.5).

**Output:** `Pulled <N> revision(s) from <remote>` + `HEAD: <rev_id_short> (fast-forwarded)` or merge-required message.

### `verso merge <rev_id> [--no-auto-resolve]`

Merge a revision into HEAD. Find LCA, perform 3-way merge with auto-resolution (Section 8.3) unless `--no-auto-resolve` is given. All merges produce clean output — overlapping edits that cannot be auto-resolved use Last-Writer-Wins (Section 8.3.5).

Create merge revision using sentinel contributor `verso-merge` and message `auto-merge` (Section 12.1), update HEAD and working copy. If conflicts were auto-resolved, report the count (e.g., `Merged cleanly (2 conflicts auto-resolved, 1 overlapping edit(s) resolved last-writer-wins)`).

### `verso comments [--all] [--resolved]`

List comments. Default: active only. Re-anchor to current HEAD for display.

### `verso suggestions [--all]`

List suggestions. Default: pending only.

### `verso apply-suggestion <suggestion_id>`

Apply a suggestion to the working copy. Does NOT auto-commit.

### `verso resolve-comment <thread_id>`

Mark a comment thread as resolved.

### `verso remote add <stem>.md <name> <url>`

Add a remote to the `[remotes]` section of `.verso.<stem>/config.toml`. Name must match `[a-zA-Z0-9_-]+`. Value is the server base URL (SHOULD be HTTPS; see Section 6.3).

### `verso remote remove <name>`

Remove a remote.

### `verso remote list`

List remotes (tab-separated name and URL).

### `verso pack <stem>.md [--force] [--assets <all|recent:N|head>]`

Pack the document into a portable `<stem>.verso` bundle in the same directory (see §22.5). Aborts if the working copy has uncommitted changes unless `--force` is given. `--assets` narrows which asset blobs are included (default `all`; see Section 23.6).

**Output:** `Packed <N> revisions into <stem>.verso`

### `verso unpack <stem>.verso [--force]`

Restore a bundle to unpacked form: extracts `.verso.<stem>/` and checks out `<stem>.md` from the HEAD blob (see §22.6). Aborts if `.verso.<stem>/` already exists unless `--force` is given; `--force` replaces the store but preserves any existing working copy.

**Output:** `Unpacked <N> revisions into .verso.<stem>/`
**Errors:** Store already exists (without `--force`) → exit 1. Corrupt or invalid bundle → exit 1.

### `verso migrate <stem>.md`

Rewrite deprecated config keys to their current form — currently, a singular `assets_dir` string to a one-element `assets_dirs` list (Section 23.1). Idempotent; a no-op if no deprecated keys are present.

**Output:** `Migrated <stem>.md config` or `no changes`
**Errors:** Both `assets_dir` and `assets_dirs` present → `error: config has both assets_dir and assets_dirs; remove one and retry` (exit 1); implementations MUST NOT guess which one to keep.

### `verso gc [--assets] [--keep-recent <N>]`

Prune asset blobs not referenced by any retained revision (Section 23.8). `--assets` selects asset blob collection (the only supported target in v1.0). `--keep-recent <N>` retains blobs referenced by the N revisions nearest HEAD, selected as defined for `recent:<N>` in Section 23.5, instead of only HEAD. Always opt-in; blobs are never pruned automatically.

**Output:** Warns before deleting, then reports `Reclaimed <N> bytes across <M> blob(s)`.

## 25.4 Exit Codes

| Code | Meaning |
|------|---------|
| 0 | Success |
| 1 | General error |
| 2 | Usage error (bad arguments) |
| 4 | Network error |
| 5 | Authentication error |

## 25.5 Abbreviated Revision IDs

- Input: minimum 8 hex characters. Ambiguous → error listing matches.
- Output: 12 hex characters by default.
- Same rules apply to comment and suggestion IDs.

## 25.6 Environment Variables

| Variable | Description |
|----------|-------------|
| `VERSO_AUTHOR_NAME` | Override contributor display name |
| `VERSO_AUTHOR_EMAIL` | Override contributor email |
| `VERSO_SERVER` | Server for `verso share` when no flag or document remote gives one. A URL or a `[servers]` name (Section 5.3) |
| `VERSO_NO_COLOR` | Disable colored output (also respects `NO_COLOR`) |

## 25.7 Configuration Precedence

For contributor identity (name and email):

1. Command-line options (if applicable)
2. Environment variables (`VERSO_AUTHOR_NAME`, `VERSO_AUTHOR_EMAIL`)
3. Global config (`~/.verso/config.toml`)
4. Git config fallback

An identity cached in the document config takes precedence over 2–4 (Section 5.2).

For the server used by `verso share`, the first source that gives a value wins:

1. Command-line options (`--server`, or the positional server argument)
2. The document's remote (`[remotes]` entry named by `--remote`, default `origin`, in `.verso.<stem>/config.toml`)
3. Environment variable `VERSO_SERVER`
4. Global config `default_server` (`~/.verso/config.toml`)
5. The implementation's built-in default

Empty `VERSO_SERVER` and `default_server` values are skipped. Values from sources 1, 3 and 4 may be `[servers]` names and are resolved as described in Section 5.3; an unknown name is an error, not a reason to move to the next source. The document remote outranks `VERSO_SERVER` because its URL and `doc_id` belong together.

For other settings:

1. Command-line options
2. Document config (`.verso.<stem>/config.toml`)

## 25.8 Output Conventions

- Errors to stderr, prefixed with `error: `
- Warnings to stderr, prefixed with `warning: `
- Normal output to stdout
- `--quiet` suppresses stdout except for output-primary commands (`show`, `diff`, `log`, etc.)
- `--verbose` adds `debug: ` prefixed diagnostics to stderr

---

# 26. Workflow Summary

Typical author workflow:

```
edit locally
  ↓
verso commit -m "draft"
  ↓
verso share
  ↓
reviewers comment on web
  ↓
verso pull
  ↓
revise locally
  ↓
verso commit -m "address feedback"
  ↓
verso push
```

No copy/paste between systems required. Comments and suggestions travel with the document.

---

# Appendix A: Conformance Test Vectors

All SHA256 values are lowercase hexadecimal. String literals use `\n` for LF, `\r` for CR, `\xNN` for arbitrary bytes.

## A.1 Markdown Canonicalization

**Test 1: Line ending normalization**
- Input: `Hello\r\nWorld\r\n`
- Expected: `Hello\nWorld\n`
- SHA256: `cc37937f1366919e300be784838d0f648684e2934fde66cd97e333ae51239761`

**Test 2: Trailing whitespace removal (tab)**
- Input: `Hello\t\nWorld\n`
- Expected: `Hello\nWorld\n`
- SHA256: `cc37937f1366919e300be784838d0f648684e2934fde66cd97e333ae51239761`

**Test 2b: Single trailing space (not a line break)**
- Input: `Hello \nWorld\n`
- Expected: `Hello\nWorld\n`
- SHA256: `cc37937f1366919e300be784838d0f648684e2934fde66cd97e333ae51239761`

**Test 3: Meaningful trailing whitespace (two spaces = hard break)**
- Input: `Hello  \nWorld\n`
- Expected: `Hello  \nWorld\n` (preserved)
- SHA256: `f5755ff05efa18e544073833aa1963073a8eb5f80a817564228b5b44a27bd96a`

**Test 3b: Three+ trailing spaces normalized to two**
- Input: `Hello   \nWorld\n`
- Expected: `Hello  \nWorld\n`
- SHA256: `f5755ff05efa18e544073833aa1963073a8eb5f80a817564228b5b44a27bd96a`

**Test 4: Blank line collapsing**
- Input: `A\n\n\n\n\nB\n` (4 blank lines)
- Expected: `A\n\n\nB\n` (collapsed to 2)
- SHA256: `0bab4f3ce82f994d1a7728edc0a5651564a3f779b88e8e21a86dd969f7788189`

**Test 4a: Blank line collapsing at document start**
- Input: `\n\n\n\n\nabc\n` (5 leading LFs, no preceding content line)
- Expected: `\n\n\nabc\n` (collapsed to 2 blank lines under the adjacent-LF-pair definition, §3.6)
- SHA256: `e920efa5a7bb7f74b765ecbcb607c8d300eebf1b01d505d4429231638dc2f4d6`

**Test 4b: All-blank document**
- Input: `\n\n\n\n\n` (5 LFs, no content at all)
- Expected: `\n` (§3.4 runs before §3.6 and consumes the entire run; §3.6 is a no-op)
- SHA256: `01ba4719c80b6fe911b091a7c05124b64eeece964e09c058ef8f9805daca546b`

**Test 5: Trailing newline**
- Input (a): `Hello` (no newline) → Expected: `Hello\n`
- Input (b): `Hello\n\n\n` (multiple) → Expected: `Hello\n`
- SHA256: `66a045b452102c59d840ec097d59d9467e13a3f34f6494e539ffd32c1bb35f18`

**Test 6: BOM removal**
- Input: `\xEF\xBB\xBFHello\n`
- Expected: `Hello\n`
- SHA256: `66a045b452102c59d840ec097d59d9467e13a3f34f6494e539ffd32c1bb35f18`

**Test 7: Unicode NFC**
- Input: `caf\x65\xCC\x81\n` (NFD)
- Expected: `caf\xC3\xA9\n` (NFC)
- SHA256: `7b49b9e063bd91a4f9252b413261f5557b9c570aa61516989499f64a62dbcdd6`

## A.2 Revision ID Computation

**Test 1: Root revision**

Content: `Hello, world.\n` (14 bytes)
Contributor: `973dfe463ec85785` (from `test@example.com`)
Message: `Initial commit`
Content SHA256: `1ab1a2bb8502820a83881a5b66910b819121bafe336d76374637aa4ea7ba2616`

Hash preimage:
```
verso-rev-v1
contributor:973dfe463ec85785
message:Initial commit
content-hash:1ab1a2bb8502820a83881a5b66910b819121bafe336d76374637aa4ea7ba2616
```

Expected `rev_id`: `b1f1c94e4ac92d2c0eef1b525d302fe4983170c463b72b2fab9576ac73b4484b`

**Test 2: Child revision**

Content: `Hello again, world.\n` (20 bytes)
Parent: `b1f1c94e4ac92d2c0eef1b525d302fe4983170c463b72b2fab9576ac73b4484b`
Contributor: `973dfe463ec85785` (from `test@example.com`)
Message: `Second revision`
Content SHA256: `ca7afc5122a92f76fee4eca87295fca89ec0eac7656c0603be080765b38db348`

Expected `rev_id`: `bdff9c23fca2a01b9db0be98349c81de8f991209c04a8bba4ed1d9b9aa532c17`

**Test 3: Merge revision**

Parents (lexicographic order):
- `da6dc80ae3aaec32fbd959611a4a893a3f8e7457c553ecea804ff20a49d3d5b7`
- `e874f336a8acfc4975527ebd42876b3ca8713a3bebbb16869ac9417744baeb90`

Contributor: `verso-merge` (reserved identity)
Message: `auto-merge`
Content hash: `870f4fd849e52f20415d526e9aa6dcfb0c046b2deffd3e7b04410556f593ec64`

Expected `rev_id`: `c58b4ff0066c9560c9f44acd4df2138a0ffaa80687bd71f5ad319f737c615eb5`

**Test 4: Root revision with an asset**

Content: `Hello, world.\n` (14 bytes)
Contributor: `973dfe463ec85785` (from `test@example.com`)
Message: `Initial commit with diagram`
Content SHA256: `1ab1a2bb8502820a83881a5b66910b819121bafe336d76374637aa4ea7ba2616`
Asset: `assets/diagram.png`, hash `a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2`, size `24680`

Hash preimage:
```
verso-rev-v1
contributor:973dfe463ec85785
message:Initial commit with diagram
content-hash:1ab1a2bb8502820a83881a5b66910b819121bafe336d76374637aa4ea7ba2616
asset:assets/diagram.png:a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2:24680
```

Expected `rev_id`: `3f674929ecd068deebab0b4286e6a0d8827fdb06d90261252eaf4d42d5951a03`

This exercises §4.1.1 rule 6: the `asset:` line is appended after `content-hash:`, and its presence changes the `rev_id` relative to what Test 1 would compute for the same contributor and content hash with a different message.

## A.3 Merge Test Vectors

Base: `Line 1\nLine 2\nLine 3\n`

**Test 1: Clean merge (non-overlapping edits)**
- Left: `Line 1\nLeft change\nLine 3\n`
- Right: `Line 1\nLine 2\nRight addition\nLine 3\n`
- Expected: `Line 1\nLeft change\nRight addition\nLine 3\n`

**Test 2: Overlapping edits (LWW resolution)**
- Left (rev `aaa`, created_at `2026-01-01T00:00:00Z`): `Line 1\nLeft version\nLine 3\n`
- Right (rev `bbb`, created_at `2026-01-02T00:00:00Z`): `Line 1\nRight version\nLine 3\n`
- Expected: `Line 1\nRight version\nLine 3\n` (later timestamp wins)

**Test 3: Identity merge (one side unchanged)**
- Left: `Line 1\nLine 2\nLine 3\n` (same as base)
- Right: `Line 1\nModified line\nLine 3\n`
- Expected: `Line 1\nModified line\nLine 3\n` (no conflict)

**Test 4: Auto-resolve — Keep both (pure insertions)**
- Base: `Line 1\nLine 3\n`
- Left (rev `aaa`): `Line 1\nalpha\nLine 3\n`
- Right (rev `bbb`): `Line 1\nbeta\nLine 3\n`
- Expected (auto-resolve on): `Line 1\nalpha\nbeta\nLine 3\n` (lex-smaller rev's insertion first)
- Expected (auto-resolve off): resolved by LWW (lex-smaller rev wins on equal timestamps)

**Test 5: Auto-resolve — Whitespace-only conflict**
- Base: `  hello world\n`
- Left: `    hello world\n` (indentation change only)
- Right: `  hello universe\n` (content change)
- Expected (auto-resolve on): `  hello universe\n` (content change wins)
- Expected (auto-resolve off): resolved by LWW

**Test 6: Auto-resolve — Sub-line merge (word-level)**
- Base: `the quick brown fox\n`
- Left: `the slow brown fox\n`
- Right: `the quick brown cat\n`
- Expected (auto-resolve on): `the slow brown cat\n` (non-overlapping word edits merged)
- Expected (auto-resolve off): resolved by LWW

**Test 7: Auto-resolve — Sub-line overlap (LWW fallback)**
- Base: `the quick brown fox\n`
- Left (rev `aaa`, created_at `2026-01-01T00:00:00Z`): `the slow brown fox\n`
- Right (rev `bbb`, created_at `2026-01-02T00:00:00Z`): `the fast brown fox\n`
- Expected: `the fast brown fox\n` (same word edited on both sides — resolved by LWW, later timestamp wins)

**Test 8: Auto-resolve — Superset (contiguous subset)**
- Base: `Line 1\nLine 2\nLine 3\n`
- Left: `Line 1\nchanged\nLine 3\n`
- Right: `Line 1\nchanged\nextra\nLine 3\n`
- Expected (auto-resolve on): `Line 1\nchanged\nextra\nLine 3\n` (superset wins)
- Expected (auto-resolve off): resolved by LWW

## A.4 Re-Anchoring Test Vectors

**Test 1: Exact position match**
- Old/New content: `The quick brown fox\n` (identical)
- Anchor: `{start: 4, end: 9, exact: "quick"}`
- Result: ATTACHED at [4, 9)

**Test 2: Text moved, exact search**
- Old: `AAA\nThe quick brown fox\nBBB\n`
- New: `CCC\nDDD\nThe quick brown fox\nBBB\n`
- Anchor: `{start: 8, end: 13, exact: "quick"}`
- Step 1 fails. Step 2: one occurrence at offset 12.
- Result: ATTACHED at [12, 17)

**Test 3: Fuzzy match — ATTACHED (sim >= 0.92)**
- Old: `The implementation works correctly\n`
- New: `The implementatian works correctly\n`
- Anchor exact: `"implementation"` (14 chars)
- Candidate: `"implementatian"`, distance=1, similarity=1-1/14=0.9286
- Result: ATTACHED

**Test 4: Fuzzy match — STALE (0.80 <= sim < 0.92)**
- New: `The implementaiton works correctly\n`
- Candidate: `"implementaiton"`, distance=2, similarity=1-2/14=0.8571
- Result: STALE

**Test 5: Fuzzy match — ORPHANED (sim < 0.80)**
- Old: `The function works correctly\n`
- New: `The funtcion works correctly\n`
- Anchor exact: `"function"` (8 chars), candidate: `"funtcion"`, distance=2, similarity=0.75
- Result: ORPHANED

## A.5 Comment ID Computation

**Test 1: Top-level (document-level) comment**

Contributor: `ff8d9819fc0e12bf` (from `alice@example.com`)
Created at: `2026-03-06T14:30:00Z`
Body: `General feedback`
Parent comment ID: none (top-level)
Anchor: `null` (document-level)

Hash preimage:
```
verso-comment-v1
ff8d9819fc0e12bf
2026-03-06T14:30:00Z
General feedback
null
null
0
0
```

Expected `comment_id`: `7ce69488f5974d51`

**Test 2: Reply to another comment**

Contributor: `ff8d9819fc0e12bf` (from `alice@example.com`)
Created at: `2026-03-06T14:30:00Z`
Body: `General feedback`
Parent comment ID: `c7a3f9b2e1d04f6a`
Anchor: `null`

Hash preimage:
```
verso-comment-v1
ff8d9819fc0e12bf
2026-03-06T14:30:00Z
General feedback
c7a3f9b2e1d04f6a
null
0
0
```

Expected `comment_id`: `223c7685c4a30242`

Note Test 1 and Test 2 share contributor, `created_at`, and body, and differ only in `<parent_comment_id>`; the distinct expected IDs confirm the field is load-bearing in the preimage (see §4.4, and issue #504).

---

# Appendix B: Security Considerations

## B.1 Content Integrity

Revision IDs are SHA256 hashes providing strong integrity guarantees. Implementations MUST verify stored objects match their `rev_id` on read and MUST verify `content-hash` matches stored content. Bundle imports MUST verify all hashes.

## B.2 Contributor Identity

Self-asserted in v1.0. MUST NOT be trusted for authorization. Implementations SHOULD warn on unexpected contributor changes. Future versions MAY add Ed25519 signing.

## B.3 Content Injection

- No conflict markers are emitted in merge output, eliminating marker injection as a concern.
- `<!-- verso:` patterns in user content MUST be escaped (insert U+200B after `<!--`).
- JSON in comments.jsonl MUST be validated against schemas before processing.

## B.4 Denial of Service

- Deep DAGs: implementations MUST use iterative algorithms for traversal.
- Large documents: SHOULD enforce configurable limits (recommended 10 MiB).
- Circular references: MUST verify DAG acyclicity on import (topological sort).
- Myers diff worst-case: implementations MAY impose maximum edit distance.

## B.5 Transport Security

- HTTPS MUST be used for the built-in default server and for any URL the implementation did not get from the user. Implementations MAY accept an `http://` URL the user gives explicitly (for example, a local development server), and MUST NOT fall back to plaintext HTTP on their own (Section 18.3).
- Every HTTPS connection, including to a user-supplied server, MUST use TLS 1.2 or later.
- Server certificates MUST be validated against system trust store.
- Bearer tokens MUST be stored with permissions no more than `0600`.

## B.6 Privacy

- Revision history is immutable — committed content cannot be retroactively removed.
- Bundle export includes full history by default.
- Contributor identities (name, email) are permanently recorded in `contributors.jsonl` and transmitted.
- Timestamps reveal edit patterns.

---

# Appendix C: Related Work

| System | Local-first | Deterministic merges | Portable review | Plain Markdown |
|--------|:-----------:|:--------------------:|:---------------:|:--------------:|
| Git + GitHub | Yes | Yes (code) | No | N/A |
| Google Docs | No | N/A | No | No |
| HackMD / CodiMD | Partial | No | No | Yes |
| Notion | No | N/A | No | Export only |
| Automerge (CRDT) | Yes | Yes | No review | No |
| **verso** | **Yes** | **Yes** | **Yes** | **Yes** |

**vs Git:** Git has no concept of review comments as first-class portable objects.
**vs Google Docs:** Documents are locked into a proprietary platform.
**vs CRDTs:** Add complexity without review workflows. verso uses CRDTs only optionally for live sessions.
**vs Pandoc/Markdown tools:** No revision tracking, comment anchoring, or merge semantics.

---

# Appendix D: Versioning and Compatibility

## D.1 Version Scheme

`MAJOR.MINOR`:
- **Major:** Breaking changes to hashing, serialization, or merge semantics. Requires new serialization prefix (e.g., `verso-rev-v2`).
- **Minor:** Backward-compatible additions (new optional fields, new CLI commands).

## D.2 Forward Compatibility

1. Implementations MUST reject unrecognized serialization prefixes.
2. Unknown JSON fields SHOULD be warned about but MUST be preserved.
3. New optional fields MAY be added in minor versions.

## D.3 Bundle Compatibility

1. Reject bundles with unsupported major version.
2. Attempt to read bundles with higher minor version, ignoring unknown fields.

---

# Appendix E: `config.toml` Schema

```toml
spec_version = "1.0"

[document]
assets_dirs = ["assets"]

[defaults]
message_required = true

[merge]
auto_resolve = true

[remotes]
origin = { url = "https://example.com", doc_id = "DOC_ID" }
```

| Section | Key | Type | Default | Description |
|---------|-----|------|---------|-------------|
| (root) | `spec_version` | string | REQUIRED | Specification version |
| `[document]` | `assets_dirs` | list of strings | `["assets"]` | Paths to asset directories, relative to the working copy location (Section 23.1). The singular `assets_dir` string key is accepted as a deprecated alias for a one-element list. |
| `[defaults]` | `message_required` | boolean | `true` | Require commit messages |
| `[merge]` | `auto_resolve` | boolean | `true` | Enable auto-resolution of merge conflicts (Section 8.3) |
| `[remotes]` | `<name>` | inline table | — | Remote configuration. Each key is a remote name matching `[a-zA-Z0-9_-]+`. Value is an inline table with `url` (string, server base URL; SHOULD be HTTPS, see Section 6.3) and optional `doc_id` (string, server-assigned document ID required for sync operations such as push/pull). The `doc_id` field MAY be omitted until after `verso share` or equivalent initial sync. |

The `[author]` section is NOT part of the document format. Author identity is resolved from environment variables, global config (`~/.verso/config.toml`), or git config, and implementations MAY cache the result here (see Section 5.2).

Vendor extensions SHOULD use `[x-vendorname]` sections. Unknown sections MUST be preserved.

---

# Appendix F: Design Rationale

This appendix documents key design decisions with brief rationale to help contributors, implementers, and reviewers understand why choices were made. (Note: Appendix C is already used for Related Work, so this appendix is placed at F. External references to "Appendix C Design Rationale" refer to this appendix.)

## F.1 Why diff3, not CRDTs

verso uses three-way merge (diff3) rather than CRDTs for DAG-level conflict resolution. diff3 is simpler to implement correctly, produces diffs that are natural to review, and deterministically detects and reports genuine conflicts while still producing a clean merge result resolved via last-writer-wins (LWW). CRDTs silently resolve conflicts, which is appropriate for real-time collaboration but undesirable when the goal is reviewed, deliberate document evolution. (CRDTs may still be used internally for optional live editing sessions — see Section 20.1 — but they do not participate in the revision DAG.)

## F.2 Why no explicit branches or refs

verso operates at single-document scope, where named branches add overhead without proportional benefit. A multi-head DAG with merge is sufficient — any revision can serve as a branch tip, and the DAG structure captures all divergence and convergence history. This avoids ref management, naming conflicts, and ref-update protocols.

## F.3 Why JSONL append-only storage

Comments and suggestions are stored in append-only JSONL files with last-record-wins semantics. This provides crash durability (partial writes corrupt at most one record), human readability (files can be inspected with standard text tools), and grep-friendly debugging. No custom binary format is needed, and the format is trivial to parse in any language.

## F.4 Why fixed re-anchoring thresholds

Re-anchoring uses fixed similarity thresholds (0.92 for ATTACHED, 0.80 for STALE) rather than configurable values. Determinism requires all implementations to produce identical anchoring outcomes, which is only possible when thresholds are constants in the specification. See Section 14 for the full re-anchoring algorithm.

## F.5 Why a REST wire protocol

The wire protocol (Section 18) uses conventional JSON-over-HTTP REST endpoints rather than GraphQL or a custom binary protocol. REST is universally supported, easy to debug with standard HTTP tools, and imposes no client-side library requirements. The negotiate/push/pull endpoint structure maps cleanly to the DAG synchronization model, and future extensions (subscriptions for live editing) can be layered on top via WebSockets without changing the base protocol.

## F.6 Why `created_at` is excluded from revision hash

The revision ID hash includes contributor, message, content hash, parent IDs, and the asset list (Section 23.2) — but not `created_at`. This allows independent replicas to produce identical revision IDs for the same logical change even when their clocks differ, and enables straightforward deduplication of revisions across disconnected collaborators. For a given `rev_id`, `created_at` is metadata that MUST NOT participate in the hash. Because independent replicas may record different wall-clock times for the same revision, if multiple instances of the same `rev_id` carry different `created_at` values (whether from local storage, sync payloads, or bundle import), implementations MUST use the earliest timestamp among them as the single canonical value, as specified normatively in Section 8.3.5. Choosing the earliest timestamp preserves the "original creation time" semantics: a lagging clock on one replica cannot inflate the canonical timestamp and thereby alter LWW merge outcomes. Deterministic merge results rely on this canonicalization rule combined with the stable hash definition, not on `created_at` being part of the revision hash.

## F.7 Why lexicographic LCA tiebreaker

When multiple lowest common ancestors exist, verso selects the lexicographically smallest revision ID. This is deterministic and trivial to implement, avoiding the complexity of Git's recursive merge strategy (which constructs virtual merge bases). The tradeoff is that the tiebreaker is arbitrary rather than semantically meaningful, but in practice multiple LCAs are rare in single-document workflows.

## F.8 Why canonicalization before hashing

Markdown content is canonicalized before computing the content hash. The eight canonicalization steps (Section 3) — encoding/BOM removal, line ending normalization, trailing whitespace handling, trailing newline normalization, tab preservation, blank line collapsing, Unicode NFC normalization, and HTML entity preservation — ensure that platform differences (Windows CRLF vs Unix LF, editor trailing whitespace behavior, tab-to-space conversion) do not produce different revision IDs for semantically identical content. Without canonicalization, deterministic merge across platforms would be impossible.

## F.9 Why `.verso.<stem>/` instead of `.verso/`

The original design followed git's model: one `.verso/` directory per working directory, found by walking up the filesystem tree. This works well for source trees but creates an unnecessary constraint for document-centric workflows — particularly notes vaults (e.g., Obsidian) where many `.md` files coexist in a flat or lightly nested directory structure.

The per-file store naming (`.verso.<stem>/`) removes this constraint. Multiple documents can share a directory without conflict. The store is always co-located with its working copy, making the relationship explicit and eliminating the need for walk-up discovery. Walk-up adds latency, produces surprising results when invoked from subdirectories, and has no meaningful use case for single-file documents.

The `.verso.` prefix groups all stores together alphabetically in directory listings, making them easy to identify and gitignore as a class. The stem is derived from the filename (always `.md` in verso), making the association between `<stem>.md` and `.verso.<stem>/` unambiguous without any configuration.

## F.10 Why tar+zstd for bundles

The original bundle format used ZIP with DEFLATE compression. ZIP was chosen for portability — it opens on all platforms without additional tooling. However, verso's `pack`/`unpack` commands handle all archive operations, so users never need to manually extract bundles. This makes cross-platform native zip support irrelevant.

tar+zstd provides meaningfully better compression ratios on text-heavy content (Markdown, JSONL, TOML) and is faster at both compression and decompression than DEFLATE. The `zstd` crate provides first-class Rust support. The `.verso` extension abstracts the internal format, leaving room to evolve compression choices in future format versions without changing the user-facing extension.

## F.11 Why assets are versioned

The original design (format version 1.0) tracked assets in a mutable metadata table and retained only the current version of each file — updating an image and committing replaced the previous bytes permanently. This kept the store small and avoided accumulating binary history in a format built for text. The cost was a class of content, every diagram and screenshot and figure, for which committing was destructive and unrecoverable, inside a format whose central promise is deterministic revision history: a revision pinned the prose exactly and then pointed at whatever happened to be in the assets directory at read time, so the same `rev_id` could render differently on two machines.

Retention is the default because losing data silently is worse than using disk. Content-addressed storage makes the common case inexpensive — a blob recurring across many revisions is stored once, and carrying an unchanged asset forward costs nothing — but that is a secondary benefit, not the justification. A document format that quietly discards the previous version of a figure has failed at the thing it exists to do, and the remedy for a store that grows too large is an explicit, opt-in `verso gc --assets` (Section 23.8), not silent overwriting.

## F.12 Why the asset list is in the revision ID preimage

A revision ID names a complete document state. Were the asset list recorded alongside the revision but excluded from the preimage, two revisions with identical prose and different images would share an ID, and replacing a diagram without touching the text would produce no new revision at all. Including the list also makes asset-only commits well-defined: `content-hash` unchanged, `asset:` lines differing, ID differing (Section 23.4).

A revision with no assets contributes no `asset:` lines, so its preimage is byte-identical to format version 1.0 and every revision ID predating this change is stable. The `size` field is redundant with `hash` for identity under the standard assumption that SHA256 is collision-resistant — finding two distinct byte sequences with the same digest is considered computationally infeasible, not mathematically impossible — and is included only so the preimage remains exactly the storage-format prefix, as it is for every other field except `created_at` (see F.6).
