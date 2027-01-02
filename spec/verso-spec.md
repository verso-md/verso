# verso Specification

> **verso** is a portable, Markdown-native document format with deterministic revision history, comments, suggestions, and optional hosted collaboration.
> The design goal is **local-first authoring + web-based review**, with deterministic merges and long-term portability.

**Format version:** 1.0 (the `spec_version` in `config.toml`)
**Document revision:** 1.0 draft (see Appendix D.5)

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD", "SHOULD NOT", "RECOMMENDED", "MAY", and "OPTIONAL" in this document are to be interpreted as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

This document defines the verso document format: what a document stores, how its IDs are computed, and how revisions merge and anchors re-anchor. Two companion documents cover the rest:

- [Sync Protocol](verso-protocol.md): replica sync, the GraphQL wire protocol, authorization, and live editing sessions.
- [CLI Reference](verso-cli.md): the `verso` command-line client.

An implementation can conform to this document without implementing either. References written **protocol §N** and **CLI §N** point to those documents. Sections 17–21 and 25–26 moved there when the specification was split; their numbers are left unused so that references to the remaining sections stay valid. Rules that apply only to `verso` commands and flags, scattered through other sections, moved to the CLI Reference as well; each place leaves a pointer.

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

The canonical form MUST be encoded as UTF-8. The canonical form MUST NOT begin with a byte order mark (BOM, U+FEFF). If one or more BOMs are encountered at the start of input, implementations MUST strip all of them (every leading U+FEFF) before proceeding, so that the output never begins with U+FEFF and canonicalization is idempotent. A U+FEFF anywhere else is ordinary content and is preserved.

Input that is not well-formed UTF-8 has no canonical form. Implementations MUST refuse it, and MUST NOT remove the invalid bytes or replace them, for example with U+FFFD.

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

> **Spaces-only lines:** Step 1 applies to a line consisting solely of two or more spaces: `"a\n   \nb\n"` canonicalizes to `"a\n  \nb\n"`. Such a line is retained as exactly two spaces and is **not** a blank line for §3.6. The same holds for any whitespace-only line that ends in two or more spaces, e.g. `"\t  "`, which becomes `"  "` (step 1 retains two spaces after stripping the tab). A whitespace-only line that does not end in two spaces (a single space, a tab, etc.) is stripped to empty by step 2 and is a blank line.

## 3.4 Trailing Newline at EOF

The canonical form MUST end with exactly one LF (`U+000A`). If the input ends with zero newlines, one MUST be appended. If the input ends with two or more trailing newlines, the excess MUST be removed so that exactly one remains.

## 3.5 Tab Preservation

Non-trailing tab characters (`U+0009`) MUST be preserved as-is. Implementations MUST NOT convert tabs to spaces or spaces to tabs. Tabs are semantically meaningful in Markdown for indentation (e.g., nested list items, code blocks). This does not conflict with §3.3 step 2, which strips trailing tabs along with other trailing whitespace.

## 3.6 Consecutive Blank Line Collapsing

A **blank line** is a position where two LF characters (`U+000A`) are adjacent with no characters between them. Equivalently, mid-document this is a line that is empty in the output of §3.3 (a spaces-only line of two or more spaces is retained as two spaces by §3.3 step 1, so it is not blank). **These two formulations differ at document start:** a leading run of *n* LF characters contains *n − 1* blank lines by this definition, because the first LF has no preceding line to terminate. The adjacent-pair formulation is normative.

Runs of **three or more consecutive blank lines** MUST be collapsed to exactly **two consecutive blank lines** (i.e., three consecutive LF characters — mid-document, the newline ending the preceding content line plus two empty lines; at document start, see "Document start" below).

Runs of exactly one or two consecutive blank lines MUST be left unchanged.

A retained spaces-only line (§3.3 step 1) is not a blank line: it contains characters between its LF characters, so it breaks a run. §3.6 counts runs on the output of §3.3, and `"a\n\n\n  \n\n\nb\n"` is therefore already canonical.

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

Conformance cases are in `spec/fixtures/canonicalization.json`.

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
3. **Contributor line:** The literal `contributor:` followed by the contributor ID (see Section 5). For regular contributors, this is the 16-character hex ID from `contributors.jsonl`. For reserved identities (Section 5.5), this is the full identity string. A contributor's `agent` (Section 5.1.2) has no line of its own: an agent's contributor ID already differs from the person's, so the same edit made by a person and by their agent has two different revision IDs. Revision IDs that predate `agent` are unchanged.
4. **Message line (optional):** If a commit message is provided, the literal `message:` followed by the commit message. The message MUST be NFC-normalized UTF-8. The message MUST be a single line; embedded newlines MUST be escaped as the two-character sequence `\n` (backslash, lowercase n). A literal backslash in the message MUST be escaped as `\\`. If no message is provided, the `message:` line MUST be omitted entirely from the preimage.
5. **Content-hash line:** The literal `content-hash:` followed by the lowercase hexadecimal SHA256 hash of the canonicalized Markdown content (as defined in Section 3).
6. **Asset lines (optional):** Zero or more `asset:` lines, one per entry in the revision's asset list (Section 23.2), immediately after the `content-hash:` line. Each line is the literal `asset:` followed by `<path>:<hash>:<size>`, where `path` is the asset's recorded path, `hash` is its lowercase hex SHA256, and `size` is its byte length encoded as unsigned base-10 with **no leading zeros** (`0` for a zero-length file; otherwise the shortest decimal representation, e.g. `24680`, never `024680`) — this is the same requirement Section 23.2 places on the stored field, so the preimage and storage-format encodings never diverge for the same entry. Asset lines MUST be sorted lexicographically (byte-wise ascending) by `path`. If the revision has no assets, no `asset:` lines are present, and the preimage is byte-identical to that of a revision written before asset lines were defined, with the same parents, contributor, message, and content hash — every revision ID predating this field remains stable.
7. The preimage ends after the final LF of the last `asset:` line, or of the `content-hash:` line if there are no assets. There MUST NOT be a trailing blank line or any additional bytes.

> **Example** (root revision, no parents):
> ```
> verso-rev-v1
> contributor:a1b2c3d4e5f67890
> message:Initial draft
> content-hash:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
> ```

Conformance cases, with the preimage of each, are in `spec/fixtures/revision-ids.json`.

### 4.1.2 Storage Format (on disk)

The on-disk representation of a revision object is the hash preimage (Section 4.1.1) — including any `asset:` lines — with the following additional fields appended **after** the last preimage line:

```
created-at:<ISO8601_UTC>\n
session:<session_id>\n
```

Rules:

1. The `created-at` value MUST be an ISO 8601 timestamp in UTC with second precision and the `Z` suffix. Example: `2026-03-06T14:30:00Z`.
2. Millisecond precision MAY be included but MUST use exactly 3 digits if present: `2026-03-06T14:30:00.123Z`.
3. The `session` line is OPTIONAL. It MUST be present only for revisions materialized from a live editing session (protocol §7; sessions are not yet implemented, so conformant writers do not emit it today). Its value is the session's UUID v4. If absent, the line MUST be omitted entirely.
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
| `anchor.exact` | string | REQUIRED | The exact selected text at comment creation time. Re-anchoring can replace it with the text it found (Section 14.9). |
| `anchor.prefix` | string | REQUIRED | Up to 64 USVs of context before the selection, within block boundaries (Section 13.2). Those that re-anchoring stores don't stop at them (Section 14.9). |
| `anchor.suffix` | string | REQUIRED | Up to 64 USVs of context after the selection, as for `anchor.prefix`. |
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
  "applied_in_rev": null,
  "accepted_by": null,
  "rejected_by": null,
  "rejection_reason": null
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
| `accepted_by` | string/null | OPTIONAL | Contributor ID of whoever accepted the suggestion, or `null`. |
| `rejected_by` | string/null | OPTIONAL | Contributor ID of whoever rejected the suggestion, or `null`. |
| `rejection_reason` | string/null | OPTIONAL | Why the suggestion was rejected, as free text, or `null`. MUST be NFC-normalized UTF-8. |

A missing `accepted_by`, `rejected_by`, or `rejection_reason` means `null`: records written before these fields existed omit them. Writers SHOULD include all three. Section 16.1 says when they are set.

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

Conformance cases for comment and suggestion IDs are in `spec/fixtures/object-ids.json`.

---

# 5. Contributor Identity

## 5.1 Contributors Table

Each verso document maintains a `contributors.jsonl` file in `.verso.<stem>/` that records all contributors who have acted on the document.

### 5.1.1 Contributor ID

A contributor is either a person or an agent acting for a person. A person's contributor ID is computed deterministically from their email address:

```
contributor_id = lowercase_hex(SHA256(lowercase(email)))[0:16]
```

The email address MUST be lowercased before hashing. The result is the first 16 characters (8 bytes) of the lowercase hex SHA256 digest.

> **Example:**
> Email: `alice@example.com`
> SHA256 of `alice@example.com` = `ff8d9819fc0e12bf...`
> Contributor ID: `ff8d9819fc0e12bf`

An agent's contributor ID is computed from the email address of the person it acts for and the agent's name (the record's `agent` field, Section 5.1.2):

```
contributor_id = lowercase_hex(SHA256(lowercase(email) + "\n" + lowercase(agent)))[0:16]
```

`"\n"` is a single LF (`0x0A`). There is no trailing newline. `lowercase(agent)` is Unicode's default full, locale-independent lowercase mapping, not ASCII-only.

> **Example:**
> Email: `alice@example.com`
> Agent: `claude`
> Contributor ID: `fa72eac7a672613c`
>
> Agent `Claude` gives the same ID. Agent `Élan` (U+00C9), with the same email, gives `7d1c064458712e34`.

> **Unicode versions:** as with NFC (Section 3.7), the Unicode version of the lowercase mapping is not fixed. Implementations with different Unicode versions can compute different IDs for an agent name containing characters whose lowercase mapping differs between those versions, such as cased characters that only the newer version defines. Such an agent then has two contributor records with the same email. An ID already in a record or revision is used as stored, not recomputed.

A person and each of their agents are separate contributors with different IDs. To find all of one person's contributors, compare the records' `email` values case-insensitively, not their IDs.

Conformance cases are in `spec/fixtures/object-ids.json`, under `contributorCases`.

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
| `agent` | string | OPTIONAL | Name of the agent that acted, e.g. `"claude"` |

If `agent` is present, an agent acted for the person that `name` and `email` describe. If it is absent, the person acted directly:

```json
{"id":"fa72eac7a672613c","name":"Alice","email":"alice@example.com","agent":"claude"}
```

`agent` MUST be NFC-normalized and non-empty, and MUST NOT have leading or trailing whitespace characters (as enumerated in Section 8.3.3) or contain control characters (Unicode category Cc). For a person, writers MUST omit the key; they MUST NOT write `null`.

### 5.1.3 Registration

Contributors are registered implicitly. When a contributor performs any action that records their identity (commit, comment, suggest, resolve, accept or reject a suggestion), the implementation MUST ensure a record for that contributor exists in `contributors.jsonl`. If no record exists, the implementation MUST append one.

The format does not require a separate registration step; tools MAY also allow adding contributor records explicitly.

### 5.1.4 Merge Semantics

When merging two documents (via unpack, pull, or merge), contributors tables are merged as a **union** by contributor ID. The result MUST be sorted by `id` lexicographically. This is conflict-free: if both sides contain a record with the same `id`, either record MAY be kept (they represent the same contributor), with one exception: if only one of them has `agent`, the result MUST have that `agent`. For this rule, an `agent` that breaks the rules in Section 5.1.2 counts as absent, and MUST NOT be kept. Tools that predate the field drop it when they rewrite a record.

## 5.2 Contributor Identity Resolution

How a tool learns a contributor's name and email is outside the document format. The CLI's rules (command-line options, environment variables, the per-user config file, git config) are in CLI §8. The format uses the resolved name and email only to compute the contributor ID (Section 5.1.1) and to fill in the contributor record (Section 5.1.2). Any identity a tool caches in the document's `config.toml` is tool state, not format (Appendix E).

## 5.3 Global Configuration

The per-user `~/.verso/config.toml` file is CLI configuration, not part of the document format. It is described in CLI §9.

## 5.4 Authentication and Signing

Contributor identity is **self-asserted**, including the `agent` name. The format has no authentication mechanism and no cryptographic signing. Future versions MAY add Ed25519 signatures over revision objects.

Implementations MUST NOT reject revisions based on contributor identity.

## 5.5 Reserved Contributor Identities

The following contributor identities are special cases that do not follow the standard contributor ID format:

- `verso-merge` — used for automatic merge revisions (Section 12.1). This identity is NOT registered in `contributors.jsonl`.
- `session:<session_id>` — used for live editing session checkpoints (protocol §7.2). This identity is NOT registered in `contributors.jsonl`.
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

Implementations MAY keep other files of their own in the store directory, such as a lock file, or a list of the annotations that are still to be re-anchored (Section 14.10). Such files SHOULD NOT be put into a bundle, and other implementations ignore them.

**Symbolic links.** The store directory, and the files and directories directly in it, MUST NOT be symbolic links. A store can come with a copied or synced folder, and whoever made it could otherwise have a comment from a server appended to a file such as `~/.zshenv`. Implementations MUST refuse to use such a store, before they write anything, and SHOULD name the link. That includes `lock`, which would be created. A command that covers several documents SHOULD leave out this one and go on. A directory above the store MAY be a symbolic link. An entry of `objects/` or `asset-blobs/` that is a symbolic link counts as missing or corrupt. Implementations MUST NOT read or write through one.

Names in these two directories can come from other people's revisions. Implementations MUST check that such a name is a hash (64 lowercase hexadecimal digits) before they use it in a path, and that what they read has that hash, or as a revision that `rev_id`.

## 6.3 File Descriptions

### `<stem>.md` (Working Copy)

The working copy is the editable Markdown file. Authors edit it directly. It MUST be co-located with its store directory.

The working copy represents uncommitted state. It MAY differ from the content of the HEAD revision blob in `.verso.<stem>/objects/`.

The working copy is a checked-out view of the HEAD content blob. When HEAD is non-null, operations that would advance HEAD and rewrite the working copy (such as fast-forward pull or merge) MUST NOT overwrite uncommitted working copy changes and MUST refuse to advance HEAD until those changes are committed or discarded. When HEAD is `null` (an empty store with no revisions yet, such as an initial checkout from a share URL), an initial pull MAY check out the remote HEAD directly.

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

Implementations that change this file MUST preserve unknown sections, and unknown keys at the top level, in known sections and in remotes (Appendix E).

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

A JSON Lines file (one JSON object per line) containing all registered contributors. See Section 5.1.2 for the schema. Append-only with last-record-wins semantics per `id`, except that if the last record has no `agent` and an earlier one does, readers MUST keep the earlier `agent`. A malformed `agent` counts as absent, as in Section 5.1.4.

### `.verso.<stem>/asset-blobs/`

Content-addressed binary asset blobs. See Section 23 for the full asset specification.

### Remotes in `config.toml`

Remote replicas are configured in the `[remotes]` section of `.verso.<stem>/config.toml`. Each remote is a key-value pair where the key is the remote name and the value is an inline table:

```toml
[remotes]
origin = { url = "https://example.com", doc_id = "DOC_ID" }
```

Remote names MUST match `[a-zA-Z0-9_-]+`. Each remote MUST have a `url` (server base URL) field and MAY include a `doc_id` field containing the server-assigned document identifier, and an `auto_push` field (Appendix E). A client that creates the server-side document (for example with `verso share`) MUST persist the returned `doc_id` in `config.toml` (protocol §3.2). Operations that require a server-side document MUST NOT proceed unless `doc_id` is present. The `url` SHOULD use `https://`; implementations MAY accept an `http://` URL the user gives explicitly (for example, for a local development server; see protocol §3.3).

## 6.4 Initialization

Initializing a document with stem `<stem>` (the CLI's `verso new`, CLI §4) MUST:

1. Reject if `.verso.<stem>/` already exists in the current directory.
2. Create `.verso.<stem>/` with the directory structure above.
3. Write `HEAD` containing `null\n`.
4. Write empty `comments.jsonl` and `contributors.jsonl`.
5. Write `config.toml` containing the current `spec_version` (Section 6.3).
6. Create `<stem>.md` as an empty file if it does not already exist.

## 6.5 Working Copy Model

- `<stem>.md` is the **mutable** editing surface. Authors modify it freely.
- `.verso.<stem>/` is the **append-only** internal store. Its contents MUST NOT be edited by hand.
- Committing reads the working copy, canonicalizes it, and writes the result into `.verso.<stem>/objects/` (the CLI's `verso commit`, CLI §4).
- Status compares the canonicalized working copy hash against HEAD's content hash (the CLI's `verso status`, CLI §4).
- When HEAD is non-null, operations that advance HEAD without committing the working copy (such as fast-forward pull or merge) MUST refuse to advance HEAD while uncommitted changes are present, leaving both HEAD and the working copy untouched. Once HEAD advances, the working copy MUST be updated to match. (An empty store with `HEAD` equal to `null` has no baseline revision and MAY check out the remote HEAD directly on an initial pull.)

`<stem>.md` MAY be a symbolic link, but only to an existing file whose real name ends in a Markdown extension (`md`, `markdown`, `mdown`, `mkd`, `mkdn` or `mdwn`, in upper or lower case) and doesn't begin with `.`. The directory that file is in doesn't matter, and can be a hidden one. Such a link can come with a copied folder, and lead to `~/.zshenv` or `~/.ssh/config`. So implementations MUST NOT read a revision's text through any other link, nor write to its target, even if that has the text of `HEAD`. An operation that would do so MUST fail before it changes anything, or, for a background sync, MUST wait as for uncommitted changes.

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

**Acyclicity.** The revision graph is acyclic by construction. A `rev_id` is the SHA-256 of a preimage that includes the sorted parent list (Section 4.1.1), so a revision's id cannot be known until its parents' ids are fixed. A cycle, including a self-parent, would require a `rev_id` to exist before it is computed (a hash fixed point or collision). Implementations therefore do not need a separate cycle-detection pass for revisions they create.

The following checks apply to revisions whose `rev_id` and `parents` are supplied rather than computed locally. Implementations MUST reject a revision that violates any of them when ingesting it from sync or from a bundle. Reading a revision already in a local store MAY be lenient, so that legacy stores remain readable; such a revision MUST still be rejected if it is later pushed or bundled:

1. `parents` MUST have at most 2 entries. N-way merges are performed sequentially (see Section 10).
2. `parents` MUST NOT contain duplicates.
3. `parents` MUST be sorted (Section 7.2).
4. Each parent id MUST be canonical: 64 lowercase hex characters.
5. `rev_id` MUST NOT appear in its own `parents` list.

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

Before step 1, implementations MUST determine whether the edit distance cap applies. When it does, Section 8.2.1 replaces steps 1–4.

### 8.2.1 Edit Distance Cap

Myers takes time proportional to document length times edit distance, so a side that rewrites most of a long document makes a merge quadratic. A fixed cap bounds that cost without making the result depend on timing.

The **edit distance** from **B** to a side is the minimal number of inserted lines plus deleted lines that turns **B** into that side, with lines as defined in Section 8.1. A replaced line counts as 2: one deletion and one insertion. The minimum is a property of the two texts, so it does not depend on which minimal edit script an implementation finds.

The cap is **2,000**. It MUST NOT be configurable: replicas using different values would produce different merge output for the same parents (Section 8.4).

When **A** and **C** both differ from **B** and from each other, and the edit distance from **B** to **A** or from **B** to **C** is greater than 2,000:

- Implementations MUST resolve the merge by Last-Writer-Wins over the whole document. The parent that wins under Section 8.3.5 supplies the entire merged text, and none of the other parent's edits are applied, including those that do not overlap the winner's.
- Strategies 8.3.1–8.3.4 are not attempted, and the result is the same whether auto-resolution is enabled or disabled (Section 8.3.6).
- The merge counts as exactly one LWW resolution and MUST be reported as Section 8.3.5 requires.

An edit distance of exactly 2,000 does not exceed the cap. The cap does not apply when a side equals **B** or when **A** equals **C**: the result is then the changed side, or the shared text (Section 8.4), with no LWW resolution, however large the change.

Neither check needs a full diff. Whether a side equals **B** or the other side is a comparison of the texts, and whether an edit distance exceeds the cap can be decided by a Myers search that stops once the distance is known to be greater than 2,000. Implementations SHOULD decide it that way: computing the complete diff first does the quadratic work the cap exists to avoid.

In an N-way merge (Section 10), the cap applies to each pairwise merge separately. Asset lists still merge by Section 23.5.

> **Compatibility note:** The cap was added after v1.0 was first published. Implementations without it merge these inputs line by line, so the two produce different merge output, and therefore different merge `rev_id`s, for the same parents, with the consequences described in Section 8.3.1. The same applies to the Section 23.5 rule that keeps a removed asset entry the merged text still references, which was added at the same time. Collaborators on a shared document should upgrade together.

## 8.3 Auto-Resolution Rules

When both sides change a region differently, implementations MUST attempt the following auto-resolution strategies **in order**. If none apply, Last-Writer-Wins (Section 8.3.5) is used as the final fallback. These rules are normative — all conformant implementations MUST apply them identically to preserve determinism. Strategies 8.3.1–8.3.4 MAY be disabled for a merge or via the `auto_resolve` config key (Section 8.3.6).

### 8.3.1 Keep Both (Insertions)

This rule applies when either of the following holds:

1. The base region is empty (both sides insert at the same point without replacing any base text).
2. The base region is non-empty and every line in it is exactly `\n` (a line with no characters before its LF), **and** each side's text for the region contains at least one character that is not whitespace (whitespace as defined in Section 8.3.3), **and** neither side's lines appear as a contiguous block within the other side's lines (as defined in Section 8.3.4). This holds for any number of such lines.

A side's **text for the region** is that side's content for the whole base region: its replacement lines, together with any base lines inside the region that the side left unchanged, in document order. A region is **started** only where both sides have an edit beginning at the same base line position, or where one side's edit begins strictly inside the base lines replaced by the other side's edit. Once started, the region **expands** to absorb every further edit from either side that begins at or before the region's current end, repeating until no edit is absorbed. Touching therefore extends a region that already exists but never starts one: for base `\n`, an edit replacing line 1 and an insertion after line 1 do not form a region, and each is applied on its own (Appendix A.3, Test 4f). If one side replaces only part of a blank run that the other side replaces in full, the region covers the whole run and the first side's text still includes the blank lines it kept (Appendix A.3, Test 4d). Case 2 is defined on canonical input (Section 3), in which no line contains a CR.

When it applies:

- Keep both sides' text for the region in the output, each exactly as that side has it.
- The text from the side with the **lexicographically smaller revision ID** MUST appear first.

Case 2 exists because a blank-line region is an insertion point in all but name. The canonical form of an empty document is `\n` (Section 3.4), so two authors who each start from the same empty root and write different content both *replace* that line rather than insert. Without case 2 the conflict would fall through to LWW (Section 8.3.5) and drop one author's entire document. The same holds at smaller scale for a run of blank lines between two sections that both sides replace with different text. Implementations MUST NOT apply case 2 to a region containing any line other than `\n`, including a whitespace-only line such as a two-space hard break (Section 3.3). If either side's text for the region is whitespace only, case 2 does not apply and the region proceeds to Section 8.3.2. If one side's lines are a contiguous block of the other's (for example, both authors begin with the same heading and one writes more), case 2 does not apply and Section 8.3.4 takes the longer side rather than duplicating the shared lines. Lines the two sides share without either being a contiguous block of the other are not deduplicated: left `X\nY\n` and right `Y\nZ\n` into a base of `\n` merge to `X\nY\nY\nZ\n`, as case 1 would for the same insertions.

> **Compatibility note:** Case 2 was added during the 1.0 draft (Appendix D.5). Implementations of earlier drafts resolve these regions by LWW instead, so the two produce different merge output, and therefore different merge `rev_id`s, for the same parents. A merge revision built by one and pushed after a merge built by the other can be rejected as non-fast-forward (protocol §3.2). Collaborators on a shared document should upgrade together.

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

Note: lines are delimited by LF (`U+000A`) only (§3.2, §8.1). After §3.2 no CR remains, and U+000B, U+000C, U+0085, U+2028, and U+2029 are **not** line terminators: they are ordinary characters that may occur inside a line (they are stripped only when trailing, per §3.3). U+000A is retained as the terminating character of each non-final line (see §8.1), and appears in the table above only for completeness.

> **Version stability:** The table above is **normative for verso** and takes precedence over any particular Unicode version's `PropList.txt`. The `White_Space` property is not covered by the Unicode property stability policy; its membership has changed across versions (U+180E MONGOLIAN VOWEL SEPARATOR was `White_Space=yes` through Unicode 6.2 and `White_Space=no` from Unicode 6.3). The table matches `White_Space` for Unicode 6.3 through 17.0. Implementations relying on a runtime `White_Space` lookup MUST verify their Unicode version agrees with this table.

For example, the line `"the quick\u{00A0}fox"` tokenizes as `["the ", "quick\u{00A0}", "fox"]`. Punctuation is not a split point — `"don't"` is a single token.

When both sides have the same number of lines as the base:

- If a line is byte-identical on both sides, take it as it is. This includes a line that both sides changed in the same way. The steps below are for the other lines.
- For each line, compute a word-level diff using the tokenization above from base to each side.
- If both sides made the same word-level edit, as defined below, make it once.
- If no other word-level edit ranges overlap between the two sides, merge both sets of word-level edits into the output line, in the order defined below.
- If any other word-level ranges overlap on any line, this strategy does not apply.
- The merged line MUST preserve the newline terminator if the base line had one. If it does not, this strategy does not apply.

**Word-level edits.** A **word-level edit** replaces the base tokens from position `start` up to, but not including, position `end` with zero or more tokens. Deletions and insertions with no unchanged token between them are one edit. An edit with `start` = `end` is an **insertion**.

**The same edit.** Edits of the two sides are the same if and only if they have the same `start`, the same `end` and the same new tokens in the same order, compared byte for byte. This holds for insertions, replacements and deletions. The same edit MUST be made exactly once, and is not an overlap. Edits that are only partly the same are different edits, and implementations MUST NOT join them: two insertions are both kept in full, and edits that overlap as defined next still do.

**Overlap.** Different edits `[s1, e1)` and `[s2, e2)` of the two sides overlap if and only if one of these holds:

- They replace or delete at least one common base token.
- One is an insertion strictly inside the other: `s2 < s1 = e1 < e2`, or the reverse.

Edits that only touch do not overlap. In particular, an insertion directly before or directly after the tokens that the other side replaces or deletes does not overlap that edit, and neither do two insertions at the same position.

**Order.** The edits MUST be applied in ascending order of `start`. For different edits of the two sides with the same `start`:

- **An insertion and a replacement or deletion:** the inserted tokens MUST come first, then the other edit. This order does not depend on the revision IDs. The base tokens at the positions that the other edit covers MUST NOT be copied to the output as unchanged text. Inserted or replacement tokens can still have the same value as one of them: with base `a b c d`, one side `a d` and the other `a c x b c d`, the merged line is `a c x d`.
- **Two different insertions:** both are kept. The tokens from the side with the **lexicographically smaller revision ID** MUST appear first.

For example, with base `a b c`, one side `a X c` and the other `a new b c`, the merged line is `a new X c`. If the first side is `a c` instead, it is `a new c` (Appendix A.3, Tests 6a to 6c).

With base `a b c d`, one side `a new b c D` and the other `a new b C d`, the merged line is `a new b C D` (Appendix A.3, Test 6d). With sides `a X c D` and `a X C d`, the edits of `b` are not the same: the second side also changes the next token, so its edit replaces `b c`, and the two overlap. If the first side is `a new b c D` and the other `a new big b C d`, the insertions are only partly the same. The merged line is then `a new new big b C D` if the first side has the smaller revision ID, and `a new big new b C D` if it has the larger one.

> **Compatibility note:** The order was added during the 1.0 draft (Appendix D.5). Earlier versions of the reference implementation could write the replaced or deleted token again after an insertion directly before it. They produce different merge output for such lines, and therefore different merge `rev_id`s, for the same parents, with the consequences described in Section 8.3.1. Collaborators on a shared document should upgrade together.

> **Compatibility note:** The rule for the same edit was added during the 1.0 draft (Appendix D.5). Earlier versions of the reference implementation wrote words twice that both sides inserted, and treated the same replacement or deletion as an overlap. They produce different merge output for lines in which both sides made the same edit but that are not the same on both sides, and therefore different merge `rev_id`s, for the same parents, with the consequences described in Section 8.3.1. They already took a line that is the same on both sides as it is. They could also apply an insertion at the wrong position if the same side deletes a word before it, also where the sides share no edit: with base `Update the docs today.`, one side `the tests and the docs today.` and the other `Update the docs tomorrow.`, they wrote `tests and the the docs tomorrow.` instead of `the tests and the docs tomorrow.` The wrong position could also change whether two edits overlap. Revisions that are already stored keep their content and IDs. Collaborators on a shared document should upgrade together.

### 8.3.4 Superset Edits (Contiguous Subset)

When one side's output lines appear as a **contiguous block** within the other side's output lines (i.e., as a prefix, suffix, or interior window):

- Take the longer (superset) side's output.
- This rule MUST NOT apply when either side's output is empty (to avoid silently reverting deletions).
- This rule MUST NOT apply when the match is non-contiguous (subsequence). Only contiguous sliding-window matches of length N qualify (i.e., the shorter side's lines appear as consecutive elements within the longer side).

### 8.3.5 Last-Writer-Wins (LWW)

When all auto-resolution strategies above fail, or when the edit distance cap applies (Section 8.2.1), implementations MUST resolve the conflict using Last-Writer-Wins:

**`created_at` canonicalization:** If a revision's `created_at` value is ambiguous (i.e., the same `rev_id` appears in multiple storage records, sync payloads, or bundle imports with differing timestamps), implementations MUST use the earliest `created_at` timestamp among all seen instances as the single canonical value before performing any comparison below. Implementations SHOULD canonicalize at ingestion time by updating the stored `created_at` to the minimum seen value whenever a lower timestamp arrives via sync or bundle import.

1. Compare the canonical `created_at` timestamps of the two parent revisions.
2. The text from the parent with the **later** timestamp wins.
3. If timestamps are equal, the text from the parent with the **lexicographically smaller** revision ID wins (consistent with existing conventions).
4. Only the winner's text appears in the output — no conflict markers, no HTML comments.
5. The losing text is always recoverable from the parent revision's content in the DAG.

Implementations MUST report the number of LWW resolutions to the user (e.g., `"2 overlapping edit(s) resolved (last-writer-wins)"`).

**Rationale:** This ensures `document.md` is always valid, renderable Markdown. The LWW case is rare — auto-resolution handles most conflicts. The losing text remains accessible via `verso show` on the parent revision.

### 8.3.6 Disabling Auto-Resolution

- Tools that merge SHOULD let the user disable auto-resolution for a single merge. The CLI's `--no-auto-resolve` flag on `verso merge` is required by CLI §4.
- Implementations MUST support an `auto_resolve` key in `[merge]` section of `config.toml` (default: `true`).
- When disabled, strategies 8.3.1–8.3.4 are skipped. LWW (Section 8.3.5) still applies as the final fallback — merges always produce clean output.

## 8.4 Determinism Guarantee

Two conformant implementations given the same **B**, **A**, **C** MUST produce byte-identical merge output, provided all inputs have been canonicalized per Section 3 and auto-resolution settings are identical.

Additional constraints:

- Non-conflicting hunks MUST appear in document order.
- Implementations MUST NOT reorder, coalesce, or split merge regions beyond what diff3 and auto-resolution (Section 8.3) produce.
- Merge MUST be commutative: swapping **A** and **C**, together with their revision IDs and `created_at` values, MUST produce byte-identical output, provided the two revision IDs differ. Two clients can therefore merge the same pair without agreeing on argument order. Every tie-break in Section 8.3 (8.3.4 longer side, 8.3.5 lexicographically smaller `rev_id`) is a function of the unordered pair, never of argument position.
- Merging with an unchanged side yields the other side (`merge(B, B, C) = C`), and merging identical sides yields that side (`merge(B, A, A) = A`). Neither law depends on the revision IDs or `created_at` values: neither side's hunks conflict, so no tie-break is consulted.

Conformance cases for Section 8 are in `spec/fixtures/merge.json`.

---

# 9. Merge Base (LCA) Algorithm

## 9.1 Definitions

- **Ancestor:** Revision X is an *ancestor* of revision Y if there exists a directed path from Y to X following parent edges. Every revision is an ancestor of itself.
- **Lowest Common Ancestor (LCA):** Revision X is an LCA of A and B if X is an ancestor of both A and B, and no proper descendant of X is also an ancestor of both A and B.

## 9.2 Algorithm

The set of LCAs of A and B is defined as follows:

1. Let *anc(A)* and *anc(B)* be the ancestor sets of A and B (each including the revision itself).
2. Let *C* = *anc(A)* ∩ *anc(B)*, the common ancestors.
3. The LCAs are the members of *C* that are not a proper ancestor of any other member of *C*.

Implementations MAY use any traversal that yields exactly this set. For example, an implementation can walk *anc(A)*, then walk from B stopping at each revision already in *anc(A)*; the LCAs are the stopping points that are not a proper ancestor of another stopping point.

If a revision reachable from A or B is missing or cannot be read, implementations MUST fail the merge-base computation. They MUST NOT treat the revision as having no parents.

## 9.3 Merge Base Selection

| Condition | Merge base |
|-----------|------------|
| Exactly one LCA | That LCA |
| Multiple LCAs (criss-cross) | Lexicographically smallest LCA by `rev_id` (bytewise comparison of the lowercase hex string) |
| No common ancestor (disjoint histories) | Empty document (zero lines), only if the user opted in (below) |

The merge base is a function of the unordered pair: the LCA set (Section 9.2) is symmetric in A and B, and the tiebreak depends only on the `rev_id`s, so swapping A and B yields the same base. Two clients merging the same pair in opposite order therefore select the same base (Section 8.4).

Conformance cases are in `spec/fixtures/merge-base.json`.

### 9.3.1 Disjoint Histories

Two histories with no common ancestor are usually two separate documents, not two edits of one. Against an empty base every line of both sides conflicts, so the merge either interleaves the two documents line by line (Section 8.3) or keeps one and drops the other (Section 8.3.5). Neither is a useful result.

Implementations MUST refuse to merge disjoint histories unless the user explicitly opts in (for the CLI, `--allow-unrelated`; CLI §4). The refusal MUST say that the histories share no common ancestor and name the opt-in. A refused merge MUST NOT move HEAD, change the working copy, or write a merge revision or any revision standing in for the empty base. (This constrains only refused merges. For an opted-in merge the empty base is only the merge input: the base is an empty document with no assets, and implementations SHOULD NOT store a revision object for it, so that computing a merge base never changes the store.) When the merge is a single operation that also imports the other history (for example merging from another local store or a bundle), the refusal SHOULD happen before anything is imported, so the store is left unchanged. Revisions already fetched by a separate step, such as `verso pull` reporting divergence (CLI §4), MAY remain in the store. Merges that run without a user present (for example a background sync loop) have no way to opt in, so they MUST stop and report the refusal instead.

When the user opts in, the merge base is the empty document and the merge proceeds as in Section 8, so every implementation produces the same merge content and parents.

Independent documents can still share a root: two first revisions by the same contributor with the same content, message, and assets have the same `rev_id` (Section 4.1.1), because `created_at` is not part of the ID. Such histories have a common ancestor and are merged normally.

---

# 10. N-Way Divergence

When more than two head revisions exist, implementations MUST resolve them via sequential pairwise merges.

## 10.1 Procedure

Given heads `heads[0], heads[1], ..., heads[N-1]`:

1. Sort all head revision IDs lexicographically.
2. Let `M_0 = heads[0]`.
3. For `i` from 1 to N-1: compute `M_i = merge(M_{i-1}, heads[i])`.
4. The final result is `M_{N-1}`.

Merge is commutative (Section 8.4) but **not associative**. Sorting the heads fixes a total order, so every client that sees the same set of heads gets the same result. A client that merges a subset of the heads and later learns of the rest can land on different content from a client that saw all heads at once. This is inherent to three-way diff3 merging (Appendix F.1), not a conformance failure.

## 10.2 Clean Intermediate Results

All pairwise merges produce clean output (via auto-resolution and LWW per Section 8.3). Subsequent merges operate on valid Markdown.

## 10.3 Anchor Re-Anchoring During N-Way Merge

Comments and suggestions MUST NOT be re-anchored after each intermediate pairwise step, but only when HEAD is the final merge result. They are then re-anchored to it as Section 14.10 says. An intermediate result that was stored as a revision can then be on the way, like any other revision that HEAD descends from.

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

Prefix and suffix capture is clamped to the **tightest** enclosing block-level construct containing the selection. Where block-level constructs nest (a paragraph inside a list item, or inside a block quote), the innermost applies, and the list marker or block quote marker that opens a block's first line is therefore excluded from captured context. (Heading markers such as `#` are part of the heading block and are not excluded.) This holds whether or not a given parser materializes a paragraph for a tight list item. Two corollaries: the indentation of an indented code block and the underline of a setext heading belong to their block's content, and a selection that spans several blocks takes its prefix from the block containing its start and its suffix from the block containing its end. If an endpoint of the selection lies outside every block (for example on a blank line between blocks), this section does not define the clamp for that side; such selections are outside the conformance fixture. Conformance cases are in `spec/fixtures/anchors.json`; the `*HexUtf8` fields there are normative.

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

## 13.4 Relationship to W3C Text Selectors

*This subsection is informative.* The verso anchor is modeled on two selectors from the [W3C Web Annotation Data Model](https://www.w3.org/TR/annotation-model/):

- `exact`, `prefix`, `suffix` correspond to the [TextQuoteSelector](https://www.w3.org/TR/annotation-model/#text-quote-selector).
- `start`, `end` correspond to the [TextPositionSelector](https://www.w3.org/TR/annotation-model/#text-position-selector): zero-based, start inclusive, end exclusive. verso counts Unicode scalar values (§13.1) and W3C counts code points; for valid text these are the same count.

Re-anchoring tries the position first (§14.1) and falls back to quote and context search (§14.2–14.4); the normalized and fuzzy fallbacks have no W3C counterpart. W3C allows several selectors on one target as alternatives, so using both together fits the model.

verso differs from the W3C model in four ways:

1. **Source space.** Offsets and quotes are over the canonicalized Markdown source, markup included, with HTML entities kept as authored (§3). The document is the Markdown file, and suggestions are spliced over that source span (§16). W3C's advice to strip tags and decode entities is aimed at HTML/XML.
2. **One match.** When several candidates match, verso picks one using context and position scoring (§14.3), or orphans the anchor. W3C's treatment of an ambiguous quote as matching all candidates is aimed at consumers that have only the quote. A verso thread belongs on one span, and every replica must pick the same one.
3. **Bounded context.** `prefix` and `suffix` are capped at 64 USVs, and those of a new comment or suggestion stop at block boundaries (§13.2). W3C sets no length limit, so the cap is a verso restriction; it bounds storage and keeps edits to neighboring blocks from weakening the match. The context stored by re-anchoring doesn't stop at block boundaries (§14.9). What is outside of the block can then count when the text occurs more than once (§14.3).
4. **Storage shape.** An anchor is one object carrying `rev`, with no `type`, so it is not W3C JSON. A W3C export would be a mapping, not a format change.

verso anchors are not readable by W3C-based tools without such a conversion, and this subsection makes no interoperability claim.

---

# 14. Re-Anchoring Algorithm

Given an anchor **A** created at revision **R_old**, to re-anchor to revision **R_new**, implementations MUST execute the following steps in order, stopping at the first step that produces a result. Section 14.9 says what is then stored: for the next revision, that is **A**. Section 14.10 says which revisions to re-anchor to if there are several new ones.

For comment anchors specifically, re-anchoring operates on thread roots only (see Section 15.1); a reply has no anchor state of its own and is never re-anchored independently (see Section 15.2). Suggestion anchors (Section 16) are unaffected by this scoping.

A result of ATTACHED in Steps 2 to 4 is subject to Section 14.7, which makes it STALE if the match may be other text. Section 14.1 says how Step 1 uses that section. For text in tables, Section 14.8 says when a match may be other text, and adds Step 1b after Step 1.

**Precondition:** If R_new content is empty and A.exact is non-empty, the anchor is ORPHANED without executing any steps. If R_new content is empty and A.exact is empty (which should not occur per Section 4.2's constraint that `end > start`), the anchor is ATTACHED at [0, 0).

## 14.1 Step 1 — Exact Position Match

Extract text at `[A.start, A.end)` in **R_new**. If it byte-equals `A.exact`, compare its surroundings per Section 14.7:

- The match is not doubtful, or it is not newly inside a word and both the prefix and the suffix fit: the anchor is **ATTACHED** at the original position. Done. (The second can only be true without the first in a table, where context can fit without being evidence.)
- The match is newly inside a word, and each of the prefix and the suffix either fits or has an empty own context in the old text: the anchor is **STALE** at the original position. Done.
- Otherwise, proceed to Step 1b (Section 14.8) if the anchored text was in a table, and then to Step 2, since the text may have moved elsewhere.

If the text at that position is different, proceed likewise.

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
   `normalize_ws(R_new content)`, by exact equality, counting overlapping
   occurrences (`a a` occurs twice in `a a a`).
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
   `code`, `[text](url)` → `text`) — with one space between the text content
   of adjacent leaf blocks (paragraphs, headings, code blocks, HTML blocks,
   thematic breaks, the text of a list item, and each table cell), then
   apply the same whitespace normalization as Step 2b (`normalize_ws`) to the
   result. Raw HTML is not an inline text node and contributes no text, only
   its block separator. An image contributes no text: its alt text is omitted
   (`![alt](url)` → nothing), because rendered-text selection never includes
   it. Track a map from each character of this normalized plain text back
   to the byte range of the (un-normalized) **R_new** content that produced
   it.
2. Compute `normalize_ws(A.exact)` and find all occurrences of it within the
   normalized plain text from step 1, by exact equality, counting
   overlapping occurrences as in Step 2b.
3. Map each match back to a USV offset range in **R_new** using the map
   from step 1, ignoring any leading or trailing whitespace of the match: the
   range starts where the source of the first matched character starts and
   ends where the source of the last matched character ends. Source that
   renders to nothing (an image, a closing `**`) between the last matched
   character and the next one is not part of the range.

- **One** occurrence: **ATTACHED** at the corresponding source span, with
  `exact` left unchanged as `A.exact` (not the source span's raw text, which
  may differ in Markdown syntax and/or whitespace).
- **Zero or multiple** occurrences: proceed to Step 4.

For a pending suggestion, a Step 1b (Section 14.8), Step 2c or Step 4 match whose source span differs from `A.exact` beyond whitespace does not move the anchor; see Section 16.2.

> **Rationale (Markdown-normalized fallback).**
> Anchors captured from rendered DOM text lose inline Markdown syntax in
> addition to hard-wrap whitespace — a comment anchored on `"...delivers.**
> Wins..."` in the browser stores `"...delivers. Wins..."` once the browser
> strips the `**` bold markers. Step 2b's whitespace-only normalization can't
> recover this, so such anchors kept falling through to Step 4's fuzzy search
> on every re-anchor even after Step 2b shipped. Step 2c mirrors what the
> renderer already did before capturing `exact`, resolving the unambiguous
> case directly; ambiguous or absent matches still fall through to Step 4.
>
> The block separator matches rendered text too: a selection that crosses
> blocks (a paragraph and the list after it, two list items, two table
> cells) reads back with whitespace between them, never with the blocks'
> text run together. Without the separator, `Para one:` followed by the list
> item `Item A` renders as `Para one:Item A`, and an anchor spanning them can
> never match here.

## 14.3 Step 3 — Context-Scored Exact Matches

For each occurrence found in Step 2, compute a context score:

```
score = (prefix_similarity * 0.4)
      + (suffix_similarity * 0.4)
      + (position_proximity * 0.2)
```

Where:

- `prefix_similarity = similarity(stored_prefix, candidate_prefix)` using the metric in Section 14.5
- `suffix_similarity = similarity(stored_suffix, candidate_suffix)`
- `position_proximity = max(0.0, 1.0 - (abs(A.start - candidate_start) / document_length))`. If `document_length` is 0, `position_proximity = 1.0`.

Candidate prefix and suffix MUST be extracted as fixed windows of **R_new** immediately adjacent to the candidate occurrence, of exactly `len(A.prefix)` and `len(A.suffix)` USVs respectively, truncated at document boundaries, so that `A.prefix` and `A.suffix` have the same length as their candidate windows before truncation. The capture rule of Section 13.2 MUST NOT be applied to candidate windows: they are not extended to 64 USVs when the stored context is shorter, and they do not stop at block boundaries.

**Truncated windows.** `stored_prefix` and `stored_suffix` are the parts of the stored context to compare. When a document boundary truncates a candidate window to 8 USVs or more, the stored context is cut to the same length, keeping the USVs adjacent to the anchor: the last `len(candidate_prefix)` USVs of `A.prefix`, or the first `len(candidate_suffix)` USVs of `A.suffix`. In every other case, including a window truncated to fewer than 8 USVs or to none, `stored_prefix` is all of `A.prefix` and `stored_suffix` is all of `A.suffix`. The minimum of 8 USVs applies to each side separately and MUST NOT be configurable.

**Empty sides.** A side is *empty* if the stored context on that side is empty. An empty side contributes no term, and the other side takes its weight. A side with stored context is never empty, even if the candidate touches the document boundary and its window has length 0; that side's similarity is then 0.

| `A.prefix` | `A.suffix` | Score |
|------------|------------|-------|
| non-empty | non-empty | `prefix_similarity * 0.4 + suffix_similarity * 0.4 + position_proximity * 0.2` |
| empty | non-empty | `suffix_similarity * 0.8 + position_proximity * 0.2` |
| non-empty | empty | `prefix_similarity * 0.8 + position_proximity * 0.2` |
| empty | empty | `position_proximity * 0.2` |

**Selection.** Select the highest-scoring candidate, breaking ties per Section 14.6.

If `A.prefix` and `A.suffix` are both empty, the anchor is **ATTACHED** to the selected candidate whatever its score. That candidate is the one closest to `A.start`, or the earlier of two equally close ones.

Otherwise:

- Score >= 0.7: **ATTACHED**.
- Score < 0.7: **ORPHANED**, or **STALE** at the original position if the text at `[A.start, A.end)` equals `A.exact` (Step 1 found it, but it is doubtful).

**Doubtful selection.** If the selected candidate would be ATTACHED but is doubtful (Section 14.7), look at the candidates that are *unchanged*: not doubtful, with both the prefix and the suffix fitting. Of those that score >= 0.7, or of all of them if `A.prefix` and `A.suffix` are both empty, select the highest-scoring one, breaking ties per Section 14.6; the anchor is **ATTACHED** there. If there is none, the anchor is **STALE** at the doubtful candidate.

Conformance cases are in `spec/fixtures/reanchor.json`.

> **Rationale (context weights and threshold).**
> The weights (prefix 0.4, suffix 0.4, position 0.2) prioritize textual context over spatial proximity: prefix + suffix account for 80% of the score, while position proximity (20%) provides locality signal without dominating. This reflects the observation that real-world edits often move text structurally (changing position) while the surrounding context remains stable.
>
> The 0.7 threshold ensures that an anchor with matching prefix and suffix (`prefix_similarity` and `suffix_similarity` both 1.0) is always ATTACHED even if its position has shifted to the opposite end of a non-empty document: in that case `position_proximity` is very close to 0, so the score is approximately `0.4 + 0.4 + position_proximity ≈ 0.8 > 0.7`. Conversely, position proximity alone (max 0.2) can never push an anchor that has stored context past the threshold — for such an anchor, matching context is always required. These constants are fixed in the spec rather than configurable to preserve deterministic convergence across replicas.

> **Rationale (empty and truncated context).**
> `similarity("", "")` is 1.0, so scoring an empty side as a match would give every candidate the same free 0.4, whatever its text. Dropping the side leaves the decision to the context that exists. Likewise, comparing a full 64-USV stored prefix with a window that a document boundary cut to 15 USVs would cap the score at about 0.69 even when all 15 match, so a correct candidate near the start or end of the document could never attach.
>
> The 8-USV minimum keeps a very short overlap from counting as a full match. Without it, a candidate two USVs from the document start could match on `**` alone, beat the correct occurrence on position, or attach after the anchored text was deleted. Such a side is compared with the whole stored context rather than dropped, because dropping it would let an equally short context on the other side decide alone. The cost is that a correct candidate within 7 USVs of a boundary can be ORPHANED. A comment that visibly lost its place is better than one attached to the wrong text.
>
> An anchor with no stored context at all still attaches, because its exact text was found. Such anchors are common (a whole list item or table cell has no context within its block), and orphaning them whenever the block moves would be worse than choosing the nearest occurrence.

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
| >= 0.92 | **ATTACHED**, or **STALE** if the match is doubtful (Section 14.7) |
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

## 14.7 Doubtful Matches

Text that equals `A.exact` can still be other text: `10` is also found in `$100`, and in the next paragraph. A match is **doubtful** if it is *newly inside a word*, or if neither the prefix nor the suffix *fits*. An anchor that Steps 2 to 4 would make ATTACHED at a doubtful match is **STALE** there instead. This section doesn't apply to a result that is already STALE or ORPHANED. In tables, Section 14.8 says when a match is doubtful and what fits.

Below, the **old text** is `A.prefix + A.exact + A.suffix`, with the anchored text at `[len(A.prefix), len(A.prefix) + len(A.exact))`, and the **new text** is the content of **R_new**, with the match at its source span. "Whitespace" is as in Section 14.2b, a line ends at U+000A, and `>` is U+003E.

### Newly inside a word

A **word character** is a character that has the Unicode property Alphabetic or the general category Nd, Nl or No, and that is one of:

- a code point below U+2E80, except U+0E00–U+109F (Thai, Lao, Tibetan, Myanmar), U+1100–U+11FF (Hangul Jamo) and U+1780–U+17FF (Khmer);
- U+FF10–U+FF19, U+FF21–U+FF3A or U+FF41–U+FF5A (fullwidth digits and Latin letters).

In particular, Han characters, kana and Hangul are not word characters: they are written without spaces between words, or with particles attached, so a neighboring character says nothing about whether a word was cut. A **digit** is a word character of category Nd, Nl or No.

A position in a text is **inside a word** if either:

- the characters on both sides of it are word characters; or
- one of the two is `.` or `,`, and the characters directly before and after that `.` or `,` are both digits.

The start or end of the text is never inside a word. A match is **newly inside a word** if its start is inside a word in the new text and the start of the anchored text isn't in the old text, or if the same is true of the ends.

### Fitting context

Stored context can include text of neighboring blocks, because re-anchoring stores the 64 USVs on each side without regard to blocks (Section 14.9). Only the part in the anchored text's own block counts, so that an anchor isn't affected by changes to other blocks. That part is found line by line, without parsing Markdown.

In a line, skip leading whitespace and `>`. The line is **blank** if nothing is left. It is a **one-line block** if what is left:

- begins with 1 to 6 `#` that are followed by whitespace or the end of the line; or
- begins with three backticks, `~~~` or `<`; or
- consists only of whitespace and one or more of a single one of the characters `-`, `=`, `*` and `_`.

A line **starts a block** if it is a one-line block, or if what is left begins with a *marker*:

- `-`, `+`, `*`, or 1 to 9 ASCII digits and `.` or `)`, followed by whitespace or the end of the line. If the next thing after that whitespace is `[ ]`, `[x]` or `[X]`, followed by whitespace or the end of the line, it is part of the marker;
- `[`, one or more characters other than `]`, and `]:`.

To strip the markers of a line that starts a block, repeat: skip whitespace and `>`; stop if the rest is a one-line block that doesn't begin with `#`; otherwise remove a marker, or a run of `#` as above, and stop if there is none.

A line is **closed** if it is blank or a one-line block, or if it is after its markers of the two kinds above, but not a run of `#`, are removed one by one.

The **own context before** a span in a text is found as follows. Take the line on which the span begins, cut off where the span ends if that is on the same line.

1. If the line starts a block, the own context begins after its markers, or is empty if they reach into the span.
2. Otherwise, if there is no line before it, or that line is closed, or the two are *split* (below), the own context begins at the start of the line.
3. Otherwise, repeat from 1 with the line before it.

It ends where the span begins. Remove whitespace and `>` from its start.

The **own context after** a span begins where the span ends. Take the line on which that is. If the whole line is closed, the own context ends with the line. Otherwise it includes each following line, up to the first that is blank, starts a block, or is split from the line before it. Remove whitespace from its end.

The **quote depth** of a line is the number of `>` in the whitespace and `>` that it begins with. A line is **indented** if that part has 4 columns or more of whitespace after its last `>`, or in all if it has none. One U+0020 directly after a `>` doesn't count, a tab advances to the next multiple of 4, and any other character is one column. Two consecutive lines are **split** if either:

- the second has a greater quote depth than the first, so a block quote opens there; or
- the second is not indented or has a smaller quote depth, and the first is *code*: it is indented, and the line before it doesn't exist, is closed, has a smaller quote depth, or is itself code.

The old text may begin within a line, without that line's `>` and indentation. So in the old text, the quote depth of the first line is never smaller than that of the second, and the first line is never code.

The **prefix fits** if:

- the own context before the anchored text in the old text is not empty, and after `normalize_ws` (Section 14.2b) of both, the new text before the match ends with it; or
- it is empty, and so is the own context before the match in the new text.

The **suffix fits** likewise, with the own context after, and with the new text after the match beginning with it. The own context before a match in the new text counts as not empty if more than 64 USVs are before the match on its line.

Conformance cases are in `spec/fixtures/reanchor.json`.

> **Rationale (doubtful matches).**
> A suggestion's replacement is spliced over the match, so attaching it to text that only looks the same changes the wrong text: `10` → `20` turns `$100` into `$200`. Making it again costs little. One side is enough to fit, because an edit next to the anchored text is common and leaves the other side alone. This makes some correct matches STALE, when both sides were edited, and can't detect a match with the same text on one side, such as `10 USD` for another amount, or one that begins or ends its block as the anchored text did, such as an amount at the end of another list item. For the same reason, a sign, a unit or a group of digits added on one side goes unnoticed: `10` stays ATTACHED in `-10`, `10%` and `10 000`.
>
> An empty own context means that the block began or ended there, so it fits as long as that is still so. An anchor with no context is therefore taken for a whole block.
>
> If the text is still at its old offsets with all of its context, but became part of a longer word, it was most likely edited there, even if the same text also occurs elsewhere, so Step 1 decides. Otherwise an unchanged occurrence wins over a doubtful one: a longer word that happens to be nearer shouldn't affect an anchor whose block only moved.

## 14.8 Text in Tables

Many cells of a table can have the same text, and each has a `|` next to it. So for text in tables, this section replaces "the prefix fits" and "the suffix fits" of Section 14.7. The context is compared in four parts, without the padding of cells, and a part with nothing but table syntax says nothing about a match. The terms of Section 14.7 are used, and tables are found line by line too.

### Tables

A **border** is a `|` that is not directly after a `\`. The **markers** of a line are what Section 14.7 strips if the line starts a block, and otherwise the whitespace and `>` that it begins with. The **cells** of a line are the parts into which borders divide the line without its markers and without whitespace at its ends. A border at the start or the end of that adds no empty cell, but every line has at least one cell. Whitespace at the ends of a cell isn't part of it. A cell is **dashes** if it has at least one `-` and no characters other than `-` and `:`.

Two consecutive lines are the **header row** and the **delimiter row** of a table if all of these are true:

- the second line has a border, all its cells are dashes, and it doesn't start a block;
- the first line isn't closed, and has as many cells as the second;
- the markers of both lines have the same number of `>`.

The table continues with each following line, up to the first that is closed, starts a block, or has another number of `>` in its markers than the delimiter row. Tables are found from the start of the text, and a line is in one table at most, so a header row that is repeated within a table doesn't start another one. Lines in code blocks are not excluded.

The old text can begin and end within a table. So there, tables are found with these differences:

- The first line may lack its markers. If it is a header row, it can have fewer `>` than the second.
- If `A.prefix` has 64 USVs or more, a table may have begun before the old text. The first line, whatever it is, and the following ones, up to where a table would end, are then the rows of a table that is **cut** at its start. The number of `>` that counts is that of the second line. If one of them is a header row and the line before it has no border, the cut table ends before that header row, and another one begins there. If no row of the cut table has a border, it isn't a table.
- If `A.suffix` has 64 USVs or more, a table may go on after the old text. A last line that is blank then doesn't end a table, and a table that includes the last line is **cut** at its end. The delimiter row may also be stored only in part: a line that has a border and isn't closed is a header row too if it is the last line, or if it is the one before that and the last line has only `|`, `-`, `:`, `>` and whitespace.

### When this section applies

This section applies to an anchor if its text begins and ends in the same table of the old text. It then applies to each match that begins and ends in the same table of the new text. Whitespace at the ends of the anchored text and of a match counts as context here, and so do the markers of a line if the text begins or ends in them: text that ends in the markers of a line ends with the line before it. If nothing else is left, this section doesn't apply. For every other match, Section 14.7 applies unchanged.

The context is the rest of that table, without the markers of its lines. (In a table that is cut at its start, the markers of the first line are the whitespace and `>` that it begins with.) It has four parts: the **rows above** the line on which the text begins, the **cells before** the text on that line, the **cells after** it on the line on which it ends, and the **rows below** that line. Each part is compared in *normal form*:

1. Remove whitespace next to borders and line breaks, and replace every other run of whitespace with one U+0020.
2. Remove whitespace from both ends of the part.
3. A part of a cell of dashes can't be told from other text. So remove whitespace, `-` and `:` from the end next to the anchored text, for the cells before and the cells after. In the old text, also remove them from the *outer end*, the one that is farther from the anchored text, if what is stored ends there because the table is cut.

The characters then have to be the same, except in the delimiter row of the new text: each of its cells is the same as every cell of the old text that is dashes, because the number of dashes only follows the width of the column. In all other rows, dashes are text like any other.

### What fits

A part of the match **continues** a stored part if it ends with it, for the rows above and the cells before, or begins with it, for the cells after and the rows below. If a word is known to end at the outer end of the stored part, then it also has to end there in the match: the next character is whitespace, a border or a line break, or there is none. A word is known to end there if both of these are true:

- before rule 3, the last character there that isn't whitespace is not `|`, `-` or `:`;
- in the old text, there is whitespace directly beyond it, or the table isn't cut there.

Each of the four parts then *fits*, has *changed*, or *says nothing*:

- **Cells before**, and likewise **cells after**: they have changed if they are not equal to those of the match. If the row itself is cut on that side, because it is the first or the last line of a cut table, it is enough that those of the match continue them. If they haven't changed, they fit if they have a character other than `|`, `-`, `:` and whitespace, and otherwise say nothing.
- **Rows above**, and likewise **rows below**: they fit if those of the match continue them, and otherwise have changed. If they are empty, they fit if those of the match are empty too. But if the table is cut on that side, and they are empty or have nothing but `|` and line breaks, it is not known what was there: they fit if the cells on the same side fit, and otherwise say nothing.

The match is **doubtful** if it is newly inside a word, if it begins in the delimiter row of its table and the rows above don't fit, or if not more parts fit than have changed. For this comparison:

- If the anchored text was all the text of its row or rows, that is one more part that fits. It was if the cells before and the cells after both have no character other than `|`, `-`, `:` and whitespace in the old text, the row is not cut on either side, and neither has changed.
- If there are no rows above, neither in the old text nor for the match, and the table is not cut there, rows below that have changed don't count: the match is still in the header row, and adding a column changes every row.
- If the match begins on the line directly below the delimiter row of its table and there are no rows below it, and both the rows above and the rows below fit, they are one part that fits, not two: many tables have the same header.

Where other sections ask whether the prefix fits, it does if neither the rows above nor the cells before have changed. The suffix fits if neither the cells after nor the rows below have.

### Step 1b — Table Search

If this section applies to the anchor, Step 1b comes after Step 1. Bring `A.exact`, without the whitespace and markers at its ends that count as context, into normal form with rule 1, and without the whitespace and `>` that each line after the first begins with. Bring the rows of each table of the new text, without their markers, into normal form with rule 1. Find all occurrences of the former in the latter. They may overlap. Here too, a cell of the delimiter row is the same as every cell of dashes, but only as a whole: in the old text, apart from whitespace, a border or the start or the end of its row has to be next to the cell on both sides, as far as the old text goes.

The span of an occurrence in the new text goes from the source of its first character to the source of its last. If `A.exact` begins with whitespace or markers that count as context, the span also includes the same characters before it, or if those aren't there, all whitespace directly before it on its line. The same applies to its end.

If no row of the table in the old text has a border and only cells that are dashes, nothing shows that the old text was a table, and not other text with borders. So if that may still be there, proceed to Step 2 instead of the next paragraph. Only if the anchor would be ORPHANED in the end, it is **STALE** at the occurrence that the next paragraph selects, if there is one. The other text may still be there if `A.exact` occurs in the new text where this section doesn't apply, not newly inside a word, and the prefix or the suffix fits there by Section 14.7, and the own context on that side has a character other than `|`, `-`, `:` and whitespace in the old text.

If any occurrences are not doubtful, select the one for which the fewest parts have changed, breaking ties per Section 14.6. Here, rows below a header row that have changed count. The anchor is placed there, and as in Step 2b, `A.exact` stays as it is. It is **ATTACHED**, or **STALE** if the anchored row is cut on both sides and as few parts have changed for another occurrence that isn't doubtful: such a row is longer than the stored context, so the distance doesn't show which one it is. If all occurrences are doubtful, or there are none, proceed to Step 2.

Conformance cases are in `spec/fixtures/reanchor.json`.

> **Rationale (text in tables).**
> A ` |` after the anchored text is found in every row, so by Section 14.7 alone, a comment on one `No` could attach to another. And aligning the columns of a table changes the padding of nearly every cell, so comments on repeated values lost their place although no text had changed. Comparing cells without their padding, and not counting table syntax as evidence, avoids both.
>
> If a row is more than 64 USVs below the delimiter row, or is long itself, what is stored of it looks like a line of a paragraph or of code that has a `|`. If such a line and a table have the same text, an anchor on the line has to stay there. So the other text comes first, although an anchor in the table can then become STALE, or attach to the other text, when only the widths change.
>
> Counting parts tolerates an edit nearby, such as another cell of the row or a new row next to it, as long as more of the context is as it was. But nothing tells a cell of a row that was moved from a cell of another row with the same values, so an anchor there is STALE unless one of the rows next to it is still the same. The edges of the table count like rows, so the first and the last row are not treated differently from others.
>
> Some matches can still be wrong, because the text around them doesn't show it. If one of two equal rows next to each other is removed, the other one is taken for it. In a table with few rows, or in rows that are longer than the stored context, another place can have enough of the same context by chance.

## 14.9 Storing the Result

Re-anchoring starts from the stored anchor each time, so what is stored decides how the edits of several revisions are judged. Implementations MUST always store the new anchor state (Section 15.2), and the anchor as said below.

**Repeated text.** If the anchor state was STALE before, and the result is ATTACHED, only the old offsets count if all of these are true:

- the match is not at the old offsets: its source span is not `[A.start, A.end)`;
- `A.exact` is not empty;
- `normalize_ws(A.exact)` occurs more than once in `normalize_ws(R_new content)`, counted as in Step 2b (Section 14.2b), or more than once in the normalized plain text of **R_new**, counted as in Step 2c (Section 14.2c). Occurrences inside words and in tables count too.

The match is then `[A.start, A.end)`, if the text there still is the anchored text: take the characters of the normalized plain text of **R_new** (Section 14.2c) whose source is in that span, remove whitespace from both ends, and compare them with `normalize_ws(A.exact)`, also without whitespace at its ends. If they are equal and there is at least one character, the anchor is **ATTACHED** at that span, with `exact` left unchanged, or **STALE** if Step 1 would not accept that match: it is doubtful, and it is newly inside a word or the prefix or the suffix doesn't fit (Section 14.1). Otherwise, it is **STALE**. For a pending suggestion, Section 16.2 applies to this match too.

The anchor is stored as follows:

- **STALE** or **ORPHANED**: the stored anchor MUST stay as it is, with its `rev`, offsets, quote and context. The match that made an anchor STALE is not stored.
- **ATTACHED**, for a pending suggestion: a new anchor MUST be stored.
- **ATTACHED**, for a comment: a new anchor MUST be stored if any of the following is true. Otherwise, the stored anchor MUST stay as it is, with its `rev`.
  - The anchor state was not ATTACHED before. (That of a new comment is ATTACHED.)
  - `start`, `end` or `exact` of the new anchor differs from the stored one.
  - The prefix or the suffix of the stored anchor doesn't fit at the match (Section 14.7, and in tables Section 14.8), and `prefix` or `suffix` of the new anchor differs from the stored one.

In a **new anchor**, `rev` is **R_new**, and `start` and `end` are the source span of the match. `exact` is the text of that span if the match was found by Step 4, and otherwise stays `A.exact`. `prefix` and `suffix` are the 64 USVs directly before and after the span, or all there are up to the start or end of the document. The capture rule of Section 13.2 MUST NOT be applied: they don't stop at block boundaries. Only an anchor without text (`A.exact` is empty, which Section 4.2 doesn't permit but older documents may have) keeps its `prefix` and `suffix`.

Re-anchoring MUST NOT change any other field of a comment or suggestion. In particular, `last_modified` MUST stay as it is: records are merged by it (protocol §4.2), so with a newer one, a re-anchored comment could win over one that somebody resolved.

Conformance cases are in `spec/fixtures/reanchor.json`, under `commitCases`.

> **Rationale (storing a new anchor).**
> A few edits near a comment, each of which leaves enough of its context, can together leave nothing of the context it was made with. If that were kept, the comment would become STALE although its text never changed and each revision only changed a little. Storing the context again when it no longer fits compares each revision with the one that was re-anchored to before it. It isn't stored again for every change nearby, as each comment would then add a record in most revisions.
>
> A STALE anchor may be on other text. With the context of that text, it would fit there in the next revision, and be ATTACHED without anybody having looked at it. With its own, each revision is compared with the one that the anchor names, as if all edits since then were made at once. The price is that after an edit of the text itself, or of both sides of it in one revision, a comment usually stays STALE until that is undone or the comment is resolved.
>
> Edits elsewhere can still change its state, as they could in a single revision. If edited text moves out of the search window of Step 4, the anchor becomes ORPHANED. And if the anchored text was edited and only one other copy of it is left, the anchor can become ATTACHED to that copy.
>
> If the text is there several times, such as in two lines `Limit: 10`, often nothing in the stored context tells the copies apart. If the anchored one was edited and then moved, the anchor would become ATTACHED to the other, and nobody would be told. So a STALE anchor is only ATTACHED to such text at its old offsets. That is looked at separately, because Steps 2 to 4 can select another span although the text is back where it was: if the source has markup that isn't in `A.exact`, Step 4 can prefer a slightly shorter span, and Step 2 finds a copy without markup first. An occurrence inside a word counts, because the edit may have put the anchored text there, as in `Limit: 100`. The price is that the anchor stays STALE if the edit is undone after the text has moved, even where the context would tell the copies apart. And if another copy moves to exactly the old offsets, the anchor can still become ATTACHED to that.
>
> The rule only applies to an anchor that was STALE directly before. One that becomes ORPHANED in between is re-anchored like any other ORPHANED anchor: if its text is there again later, even several times, it can become ATTACHED to any copy of it.
>
> A suggestion can only be applied if its anchor is for the current revision, so that is always stored.
>
> The result depends on the revisions that an anchor was re-anchored to on the way, not only on the last one. The cases `commits/comment-context-edited-on-both-sides` and `commits/both-sides-edited-at-once` show this for the same two edits. Section 14.10 says which revisions these are.

## 14.10 Several Revisions at Once

HEAD can move by more than one revision at a time, as in a pull, a merge or a sync, and a comment or suggestion that comes along can be for any revision. Implementations MUST then re-anchor each annotation to every revision on a chain that leads to the new HEAD, in this order, and to no others:

1. **Start.** The chain starts at the revision that the stored anchor names (`A.rev`), and the anchor state there is ATTACHED, whatever state is stored. Nothing is done for that revision itself. If it is HEAD, the annotation stays as it is.
2. **Order.** In a chain, each revision is a parent of the next, and the last one is HEAD. If merges make several chains possible, take the one with the most revisions. If several have the most, compare the IDs of their first revisions that differ, and take the chain where that is lexicographically smaller.
3. **Each revision.** Re-anchor to each revision of the chain after the first, as in Sections 14.1 to 14.9 and 16.2. The anchor and the state that Section 14.9 stores are those to start from for the next. Only the last ones need to be written.

There is no limit on the number of revisions, and implementations MUST NOT leave any out because there are many. A server can reject a push that would take too much (protocol §3.2).

The start isn't known if HEAD doesn't descend from `A.rev`, if that revision isn't available, or if its content doesn't have the anchored text at `[A.start, A.end)`. It has it if the text there is `A.exact` after both are passed through `normalize_ws` (Section 14.2b), or if its plain text is, compared as in Section 14.9 (**Repeated text**). Then, the annotation MUST be re-anchored with the stored state: if it was already re-anchored to an earlier HEAD that the new one descends from, to each revision on the chain from there, and otherwise to the new HEAD only.

A revision whose content isn't available is left out. One whose parents aren't known is on no chain, so if that leaves no chain from `A.rev`, the start isn't known either.

Implementations MAY skip work that doesn't change the result. In particular, if an annotation was re-anchored to an earlier HEAD as this section says, and that is on its chain, they can go on from there with the stored anchor and state. So for a commit, whose only parent is the HEAD before, one step is enough. They MAY do the same for an annotation that they re-anchored to that HEAD by the rules before this section was added (2026-12-31). If the chain doesn't go through that HEAD, as can happen in a merge, they MAY re-anchor such an annotation directly to the last revision that its chain to that HEAD and its chain to the new one have in common, and go on from there if that leaves its anchor as it is.

An annotation that was stored without being re-anchored, as after a pull of diverged histories (protocol §2.2), was not re-anchored to HEAD, and its state is for another copy's HEAD. Implementations have to remember which ones these are, because the record doesn't tell.

Conformance cases are in `spec/fixtures/reanchor.json`, under `historyCases`.

> **Rationale.**
> Each step compares one revision with the one before it, as when it was committed. So copies with the same history agree about an annotation, whether they got the revisions one by one or together, if there are no merges between the revision it was made on and HEAD. If only the last revision counted, small edits on both sides of a text would count together, and a comment would be STALE in one copy and ATTACHED in another.
>
> Copies can also differ if the start isn't known. For example, a comment made on uncommitted changes names the revision before them. The copy where it was made follows it from there step by step, and one that gets it later with several revisions only has HEAD to compare it with.
>
> An anchor is only stored where it is ATTACHED (Section 14.9), or where the annotation was made. So its `rev` says where to start, and that its state was ATTACHED there. The stored state can be for a later revision, or from an implementation that skipped some.
>
> With a merge, the chain has to choose a side: going through the revisions of both sides in turn would compare texts that don't follow from each other. The longest chain has the smallest steps, so the fewest edits count together. It also doesn't depend on which side a copy was on, as long as its stored anchor is still the same. Copies can still differ if one of them stored a new anchor on the side that the chain of the other doesn't go through. An anchor only stores the last place, so that can't be undone.
>
> With a limit, copies would differ again after a long time without a sync. The cost is that of the same commits one by one.

---

# 15. Comment Thread Semantics

## 15.1 Thread Structure

A thread is a top-level comment and its replies. The top-level comment has `thread_id == id` and `parent_comment_id == null`. Replies have `thread_id` matching the top-level comment's `id` and `parent_comment_id` set to the comment being replied to.

Replies within a thread MUST be displayed in `created_at` order (ascending). If two replies have identical `created_at`, they MUST be ordered by `id` lexicographically.

## 15.2 Anchor States

| State | Meaning |
|-------|---------|
| ATTACHED | Anchor reliably placed in current revision |
| STALE | Text found that may not be the anchored text any more: it, or the text on both sides of it, has changed, or it is now part of a longer word or number, or in a table it may be in another cell; flagged for review |
| ORPHANED | Anchor text removed or unrecoverable |

Threads MUST never be silently deleted. STALE and ORPHANED threads retain their anchor, with the original `exact` text for reference, and become ATTACHED again if that is the result of re-anchoring them to a later revision (Section 14.9, which limits this for a STALE anchor whose text is there several times). The offsets of such an anchor are for the revision that it names, and not for the current one.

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
| `rejected` | Declined by a reviewer |
| `not_applicable` | Cannot be applied (an overlapping suggestion was applied) |

A change of state records who made it (Section 4.3):

- Accepting a suggestion MUST set `accepted_by` to the contributor who accepted it. Accepting a `rejected` suggestion MUST also set `rejected_by` and `rejection_reason` to `null`.
- Rejecting a suggestion MUST set `rejected_by` to the contributor who rejected it, and `rejection_reason` to the reason if one was given. The time of the rejection is `last_modified`.
- Marking a suggestion `not_applicable` MUST NOT set any of these fields.

## 16.2 Application Rules

- Implementations MUST NOT apply suggestions with STALE anchors, automatically or on request.
- A suggestion's `anchor.exact` MUST be the source text at `[start, end)` of the revision `anchor.rev` names, not rendered text: its replacement is spliced over that source span. A server accepting a new suggestion against a revision it holds SHOULD reject one whose `exact` differs.
- A suggestion's replacement is written for its anchored text, so re-anchoring (Section 14) MUST NOT move a pending suggestion onto changed text. When re-anchoring a pending suggestion, if the source span the algorithm selects differs from `A.exact` after both are passed through `normalize_ws` (Section 14.2b; whitespace runs, including leading and trailing ones, collapse to a single space but are not removed), or if the algorithm's result is STALE, the suggestion keeps its original anchor unchanged (Section 14.9) and its anchor state is **STALE**. It remains `pending`, so restoring the text re-attaches it on a later re-anchor (unless the text is there several times and has moved, Section 14.9); implementations MUST refuse to apply it while it is STALE. Moving the anchor instead would splice the replacement over an approximate range, leaving part of the edited text behind or silently reverting the edit.
- When applying a suggestion, implementations MUST check all other pending suggestions for anchor overlap. Overlapping suggestions MUST be marked `not_applicable`.
- Applying a suggestion modifies the working copy but does NOT auto-commit; creating a revision from the result is a separate step (CLI §4, `verso suggest apply`).

---

# 17–21. Synchronization, Wire Protocol, Comment Sync, Live Editing, Authorization

These sections moved to the [Sync Protocol](verso-protocol.md), which is versioned separately from the document format:

| Section | Now |
|---------|-----|
| 17. Synchronization Model | protocol §2 |
| 18. Wire Protocol | protocol §3 |
| 19. Comment Synchronization | protocol §4 |
| 20. Live Editing Sessions | protocol §7 |
| 21. Authorization | protocol §6 |

---

# 22. Portable Bundle Format

## 22.1 Overview

A `.verso` bundle file is a portable, self-contained archive for sharing a document via email, file transfer, or any binary-capable channel. The bundle contains the complete store, except for the `[author]` in its `config.toml` (Section 22.5); the working copy is reconstructed from the HEAD content blob on unpack.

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

## 22.5 Bundle Creation

Creating the bundle `<stem>.verso` in the same directory as the working copy (the CLI's `verso pack`, CLI §14.1) proceeds as follows:

1. Determine the asset transfer scope (Section 23.6) and verify that every asset blob required by that scope — at minimum, every blob referenced by HEAD's asset list — is present in `asset-blobs/`. Abort if any required blob is missing.
2. Open a temporary output file and begin writing a zstd-compressed tar stream.
3. Write `manifest.json` as the first tar entry (constructed in memory — MUST NOT be written to `.verso.<stem>/`).
4. Stream the remaining contents of `.verso.<stem>/` as subsequent tar entries, restricting `asset-blobs/` to the blobs selected by the transfer scope in step 1 rather than the full local cache. If `config.toml` has an `[author]` section (Appendix E), it MUST be left out: it says who uses the store, not who the recipient is. The rest of `config.toml` MUST be kept, as Appendix E requires.
5. Finalize the stream, then atomically rename the temporary file to `<stem>.verso`.

Bundle creation is non-destructive. It does not remove the store or working copy. On any error before the rename, the temporary file MUST be deleted and any existing `<stem>.verso` MUST be left intact.

## 22.6 Bundle Unpack

Restoring `<stem>.verso` to unpacked form in the same directory (the CLI's `verso unpack`, CLI §14.2) proceeds as follows:

1. Validate manifest format and version.
2. Determine the stem from the bundle filename by stripping only the trailing `.verso` suffix (e.g., `foo.bar.verso` → stem `foo.bar`).
3. Refuse to extract if `.verso.<stem>/` already exists. Implementations MUST abort unless the user has explicitly asked to replace the store, in which case the existing store is replaced entirely, except for its `[author]` and assets directories (step 4). Implementations MAY also keep its `[sync] excluded` and an `auto_push = false`.
4. Extract archive contents into `.verso.<stem>/`, except `manifest.json`, which MUST NOT be written anywhere. An `[author]` section in the bundle's `config.toml`, as in bundles from older implementations, MUST be ignored and MUST NOT be written to the store. If the bundle's `config.toml` isn't valid TOML, implementations MUST abort, as in step 5. If a store is replaced under step 3 and its `config.toml` has an `[author]`, the new store MUST keep that one. If it has none, or its `config.toml` can't be read, the new store has none. For this, a `config.toml` counts as one that can't be read if it isn't valid TOML, if `spec_version` or the `name` or `email` of its `[author]` is missing, or if a setting that the implementation uses has a value of the wrong type. The same applies to `assets_dirs` in `[document]`, and to its alias `assets_dir`: those of the bundle MUST NOT be used, as they would decide which of the user's files a commit records. The new store has those of the replaced one, or none, which means the default. Implementations SHOULD tell the user which directories of the bundle they leave out.
5. Verify integrity: all object hashes MUST match their filenames, and this applies to `asset-blobs/` entries as well as `objects/` — every asset blob's SHA256 MUST match its archive filename, regardless of whether it is referenced by the restored HEAD revision. Revision objects MUST have valid `rev_id` values and all referenced content blobs MUST be present. If any check fails, implementations MUST abort, remove the partially extracted `.verso.<stem>/`, and leave any pre-existing `<stem>.md` untouched.
6. Check out the HEAD content blob to `<stem>.md`. If `<stem>.md` already exists and differs from the HEAD blob, warn but do not overwrite — the working copy is intentionally preserved. This applies even when the store was replaced under step 3: replacement affects the store only, not the working copy. If `<stem>.md` is a symbolic link that Section 6.5 doesn't allow, or the store to replace has one (Section 6.2), implementations MUST abort before step 4.
7. Restore asset working copies from `asset-blobs/` according to the HEAD revision's asset list (Section 23). If an asset working copy already exists, apply the same "warn but do not overwrite" rule as the working copy. An entry whose path Section 23.9 doesn't allow to be written is skipped, with a warning that names it, and the others are still restored. The same applies to a file that the file system can't write, for example because its name is too long or another file has the place of its directory. A blob that is missing or doesn't match its hash is an error in the bundle, and implementations MUST abort, as in step 5.

## 22.7 Packed-Mode Operation

Moved to CLI §12. Operating on a bundle without unpacking it is client behavior, not part of the bundle format.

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

The singular `assets_dir` string key is accepted as a deprecated alias equivalent to a one-element `assets_dirs` list, so stores created before this field existed keep working. Tools SHOULD offer a way to rewrite it to `assets_dirs` (the CLI's `verso migrate`, CLI §4).

If a `config.toml` sets **both** `assets_dir` and `assets_dirs`, implementations MUST reject the configuration with an error naming both keys, rather than silently preferring one. Because which key wins determines which references the commit scanner treats as assets, and that set feeds directly into the revision ID preimage (Section 4.1.1), letting precedence vary by implementation would let two conformant implementations compute different `rev_id`s from the same working copy and config. A tool that rewrites the deprecated key MUST refuse to run (rather than guess) when both keys are already present, and instead report the conflict for the user to resolve by hand.

Multiple documents in the same directory MAY share an assets directory — this is in fact the default, since every document defaults to `["assets"]`. Each document maintains its own blob cache in its own store and tracks only the assets its own Markdown references; implementations MUST NOT treat the contents of an assets directory as belonging to any single document.

### `assets_dirs` scopes reference scanning; recorded paths are authoritative afterward

`assets_dirs` tells the reference scanner (Section 23.3) which working-copy references to treat as assets. Three operations run that scanner: creating a revision from the working copy (the CLI's `verso commit`); content validation (the CLI's `verso validate`), when finding the working copy's references to check; and status reporting (the CLI's `verso status`) when classifying working-copy references that are not yet in the head revision's asset list (Section 23.7's **new** and **missing** categories — a path can't be checked against an asset list it isn't in yet). No other operation uses `assets_dirs` to decide what is an asset. Once a revision records an asset entry, the recorded `path` is authoritative for every operation downstream of that revision — unpack restoration, bundle contents, the HTTP serve route (protocol §5.6), and status's **de-referenced** category all resolve through the revision's own asset list (Section 23.2), never through config. Only new contents need `assets_dirs` again: a commit records them, and status reports them as **modified**, only for a file in one of these directories (Section 23.3).

`assets_dirs` is the user's own choice of which files a commit may read, so it MUST NOT be taken from someone else: it is not synced, and unpacking a bundle ignores it (Section 22.6). It can still come with a store that is copied as a folder.

This is what makes the key safe to change. Recorded paths carry their directory prefix and sit inside the revision ID preimage (Section 4.1.1), so they are immutable by construction. If config were consulted downstream of commit, renaming `assets` to `media` would leave every past revision pointing at a directory the implementation no longer believes in — an unresolvable divergence, since the paths cannot be rewritten without changing every revision ID. Because config is read only by the scanner (at commit, at validation, and at status), a change to `assets_dirs` affects future commits, validation runs, and status runs only; older revisions keep restoring, packing, and serving exactly where they always did.

Recorded paths MUST retain their directory prefix (e.g. `assets/diagram.png`, not `diagram.png`). The prefix is what lets a path disambiguate between multiple configured directories and what lets unpack place a file without consulting config.

## 23.2 Revision Metadata

Each revision object includes an `assets` field: a list of asset entries describing every asset referenced at that revision, sorted lexicographically (byte-wise ascending) by `path`. Each `path` MUST appear at most once in the list; a Markdown file that references the same asset more than once (e.g. the same image embedded twice) MUST still produce exactly one entry for that path, so that revision IDs do not depend on how many times a path happens to be referenced.

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `path` | string | Yes | Path from the document root, including its directory prefix (e.g., `"assets/diagram.png"`). MUST NOT contain `..` segments, an absolute path, a `:` character, or a line break (`LF`/`CR`), and a new entry MUST NOT contain a `\` character — see Section 23.9. |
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

Creating a revision from a working copy MUST scan the **canonicalized** Markdown content (Section 3) that will become the revision's content blob — not the raw working-copy bytes — for references to files that the document shows, as defined below, and record those that are in scope. Scanning before canonicalization can record a path that Unicode-normalizes differently than the committed content (e.g. an NFC/NFD difference introduced by §3.7), producing an asset entry whose `path` does not match the reference the committed Markdown actually contains, which then fails to resolve on restoration or HTTP serving.

The governing principle is **renderability, not intent**: a form is tracked only if it causes the referenced file to be rendered inline as part of the document, since that is what makes a mismatched or missing file break the format's byte-identical-rendering guarantee (Appendix F.11). A bare link merely mentions a path — the document renders identically whether the target exists, is absent, or changes — so it is not tracked.

Asset lists are part of revision IDs, so all implementations have to find the same paths. Wherever this document says that Markdown references a path, it means this definition. Conformance cases are in `spec/fixtures/assets.json`.

### Which References Count

The content is parsed as [CommonMark 0.31.2](https://spec.commonmark.org/0.31.2/), with tables, strikethrough and task list items as in [GitHub Flavored Markdown](https://github.github.com/gfm/), and with GitHub's footnotes. No other extension is on; in particular, URLs in plain text are not links. If the first line of the content is `---` or `+++`, and a later line is the same, the lines up to and including the next such line are front matter and are not parsed. Whitespace at the end of these lines is ignored.

These have an address that refers to a file:

- **Images** (`![...](...)`, and the full, collapsed and shortcut reference forms). The address is the link destination, as CommonMark defines it, with backslash escapes and character references decoded. Outside angle brackets, parentheses in it can be nested up to 32 deep, as on GitHub. A title makes no difference. Only the text of an image's description is shown, so an image or a tag in it does not count. A footnote reference can be in the description, as in `![Figure 1[^1]](...)`. There is no limit on how many references use a definition.
- **The start tags `<img>`, `<video>`, `<audio>` and `<source>`** in raw HTML, if they have a `src` attribute. Each HTML block, and each piece of inline raw HTML, is read by itself. The rules are those of HTML, except for character references: names can be in upper or lower case, a value can be in double quotes, in single quotes or without quotes, and the first of several `src` attributes counts. There are no tags in comments, in the content of `<script>`, `<style>`, `<textarea>`, `<title>`, `<xmp>`, `<iframe>`, `<noembed>` or `<noframes>`, or after the start of a tag or comment that is not closed. The address is the attribute's value after these steps: decode character references as CommonMark defines them (so they end in `;`, and `&#150;` is U+0096), remove spaces and control characters (U+0000 to U+0020) from both ends, remove every tab and line break, and replace each `\` with `/`.

It follows that nothing in a code span, a code block or an HTML comment is a reference, nor is text with an escape, such as `\![...](...)`. An image in a footnote counts even if nothing refers to the footnote.

### From an Address to a Path

1. Drop everything from the first `?` or `#` on.
2. If the rest is empty, begins with `//`, or begins with a scheme (an ASCII letter, then any number of ASCII letters, digits, `+`, `-` and `.`, then `:`), it is not a reference to a file of the document.
3. Drop one `/` from the start, if there is one. The document's directory is the root.
4. Decode percent-encoding, **once**. A `%` without two hexadecimal digits after it stays as it is.
5. Drop the segments that are `.`.

The result is the path. If it is not valid UTF-8, or Section 23.9 does not allow it, the reference records nothing, and implementations SHOULD warn if the path is in scope. So `assets/%2e%2e/x.png` is refused as `assets/../x.png` is: `..` is never resolved. Nothing else is changed. In particular, a character that was percent-encoded is not normalized to NFC, and `assets//x.png` is not the same path as `assets/x.png`.

Since percent-encoding is always decoded, `assets/a%20b.png` refers to the file `a b.png`, whether or not it exists, and never to a file whose name has a literal `%20` in it. A reference to that file is written `assets/a%2520b.png`, which is also what a browser needs.

A path is **in** a directory if it begins with the directory's own path and a `/`, and does not end there. This comparison ignores `.` segments and empty segments in both, as in `./assets/`. No path is in a directory that has no other segments, so `.` in `assets_dirs` has no effect here. The **assets directories** are those in `assets_dirs`, and no others.

A path is **in scope** if it is in an assets directory, or if the HEAD revision's asset list has an entry for it. So an asset that is still referenced stays recorded when `assets_dirs` doesn't list its directory. Other files in that directory are not in scope.

The HEAD revision can come from someone else, and name any file that the user has. So a path that is in scope only because of HEAD keeps its entry, but new contents are not recorded for it.

### What Is Recorded

For each distinct referenced path in scope (Section 23.2 — repeats of the same path collapse to one entry):

1. If the path is in an assets directory, is not hidden there (see below), and exists as a file: compute the SHA256 hash of the file contents, write the blob to `asset-blobs/<hash>` if not already present, and record the path, hash, and size as an asset entry on the new revision.
2. If the path does not exist on disk: implementations SHOULD warn but MUST NOT fail the commit. If the HEAD revision's asset list already has an entry for this path, that entry MUST be carried forward unchanged into the new revision's asset list — a file that is transiently missing but still referenced is not a de-reference (Section 23.7's **missing** category exists precisely to describe this state without altering history). If HEAD has no entry for this path either (the asset was never successfully tracked), the new revision simply has no entry for it, the same as any other never-committed asset.
3. If the path is in no assets directory, or is hidden there, but the HEAD revision's asset list has an entry for it: that entry MUST be carried forward unchanged, whatever is on disk, and the contents of the file MUST NOT be stored. If the file exists and has other contents, implementations SHOULD warn, naming the file and how to include it: by adding its directory to `assets_dirs`. They SHOULD NOT suggest that for a path with a segment that begins with `.`, such as `.ssh/id_rsa`. A file that can't be read MUST NOT fail the commit. Implementations SHOULD compare the size first, and read the file only if it is the same.
4. If the path is in an assets directory, but is hidden there, and HEAD has no entry for it: nothing is recorded, and implementations SHOULD warn.

A path is **hidden** in an assets directory if a segment of it after that directory begins with `.`, as Section 23.9 says for the files that aren't written. So `assets/.env` is hidden with `assets_dirs = ["assets"]`, and `.images/a.png` isn't with `assets_dirs = [".images"]`.

A file that Section 23.9 doesn't allow to be read counts as one that does not exist, but implementations SHOULD say why in the warning.

A commit does record a file that Section 23.9 allows to be read but not to be written, such as `assets/plan.pdf`. Then others get its contents in the revision, but no file on disk. Implementations SHOULD warn when they record new contents for one. Somebody else's copy of such a file isn't updated either, so it can have older contents than HEAD. If its contents are not those in HEAD's entry, but an ancestor of HEAD records the same path with their hash, the commit SHOULD carry HEAD's entry forward unchanged and warn. Otherwise the commit would undo the newer change. Only the ancestors' asset lists count: a blob in `asset-blobs/` can be another file's, and can be missing after garbage collection. The warning SHOULD say how to record the old contents on purpose: save the file under another name, and change the reference.

The asset list is **derived** from the references in the committed content. It is not a manifest the user curates; there is no separate operation to add or remove an asset entry.

**Entries with `.` segments.** Paths used to be recorded as the text had them, so an existing revision can have an entry such as `assets/./x.png`. It is an entry for the path without `.` segments (`assets/x.png`), and wherever this document compares the paths of entries with each other or with a referenced path, `.` segments don't count. An entry that a new revision takes over, also in a merge, gets the path without them, and keeps its hash and size. If two entries of one revision have the same path then, the one that was recorded without `.` segments counts, or if there is none, the first by its recorded path. An entry whose path would be empty or absolute without them, such as `.//x.png`, keeps it, and no reference is for it. If a commit would change nothing else, there is nothing to commit. Percent-encoding in a recorded path is part of the file's name, and is never decoded here.

This applies when a revision is created. The asset list of an existing revision is what it says, and is never derived again: implementations MUST NOT reject or change a revision because a scan of its content gives other paths. Files that were missing at the commit are one reason for that, and revisions from before these rules are another.

### Warning on Untracked Image References

A reference that is not in scope produces no asset entry. The CLI warns about such image references when committing (CLI §15.1). That warning is not part of the document format, and it never changes which asset entries a revision records.

### De-referenced Assets

When a commit removes the last reference to an asset, the new revision's asset list simply omits it. This is non-destructive: the prior revision's list still names the asset, and its blob is retained, so it remains recoverable through history.

Commit does not report this de-referencing; status reporting does (Section 23.7; CLI §15.1).

## 23.4 Versioning

Assets have full revision history, derived rather than separately stored: because every revision snapshots its complete asset list, history comes from walking the revision DAG — no separate log file is needed.

How the CLI displays asset changes in `log` and `diff` is defined in CLI §15.2.

If the Markdown content has not changed but referenced assets have (new, modified, or removed), a commit MUST still create a new revision: `content-hash` is unchanged, but the `asset:` lines differ, producing a new revision ID.

## 23.5 Transfer Scope and Asset Merge

Assets travel with revisions. Both sync (protocol §5) and bundles (Section 23.6) transfer asset blobs; this section defines which blobs a transfer selects and how asset lists merge.

Asset blobs are stored locally in `.verso.<stem>/asset-blobs/<hash>`, keyed by the lowercase hex SHA256 of the file contents, and are retained indefinitely absent explicit pruning (`verso gc --assets`, Section 23.8).

**Transfer scope.** By default, a transfer includes **all** blobs the receiver lacks, not merely those referenced by the new head, so a recipient can check out any revision in the document's history and see its assets as they were. An explicit scope MAY narrow this (in the CLI, the `--assets <mode>` option):

| Mode | Meaning |
|------|---------|
| `all` | Default. Every blob the receiver lacks. |
| `recent:<N>` | Blobs referenced by the N revisions nearest HEAD in the revision graph, by breadth-first distance following parent edges. |
| `head` | Only blobs referenced by the new head. |

`head` produces a transfer whose history is present but not viewable; implementations SHOULD say so when it is used.

`recent:<N>` MUST select exactly N revisions (or all revisions, if fewer than N exist), even when more revisions share the cutoff distance — as is common immediately after a merge, where both parents sit at the same BFS depth. When distance alone does not narrow the set to exactly N, implementations MUST break ties by **lexicographically smaller** `rev_id`, taken over revisions at the cutoff distance in ascending order until N is reached. This is the same tiebreak convention used elsewhere in the spec (Section 8.3.5, Section F.7) and ensures two replicas computing `recent:<N>` for the same DAG select the identical blob set.

Verification of received asset blobs is defined in protocol §5.3 (sync) and Section 23.6 (bundles).

**Merge.** Blobs are immutable and content-addressed; the server and client MUST NOT merge assets by path or by last-writer-wins-by-timestamp. A 3-way merge of asset lists mirrors revision merge:

- Both sides unchanged: keep as-is.
- One side changed, the other didn't: take the changed side.
- Both sides changed the same path to the same hash: no conflict.
- Both sides changed the same path to different hashes: conflict. Resolve exactly as Section 8.3.5 defines for text: canonicalize each parent's `created_at` (earliest value seen for that `rev_id`), then the entry from the parent with the **later** canonical timestamp wins; if the timestamps are equal, the entry from the parent with the **lexicographically smaller** `rev_id` wins. Report the conflict to the user, as for text LWW resolutions.
- One side removed a path, the other didn't change it: accept the removal, unless the merged Markdown still references the path. Then the entry is kept unchanged, and this is not a conflict. (For example, the text that dropped the reference lost under Section 8.2.1 or 8.3.5, or the other side added a second reference.)
- One side removed a path, the other modified it: conflict. Report to the user; default to keeping the modified version.

The *set of paths* in a merge revision's asset list comes from scanning the merged Markdown for references, as defined in Section 23.3 — derivation is authoritative for membership. An entry of either parent is kept if the merged Markdown references its path, whatever directory it is in: `assets_dirs` is not synced, so a merge MUST NOT depend on it. A referenced path that neither parent has an entry for gets none. The list-merge rules above resolve only which *hash* a path takes when both sides changed it. A path that survives list merge but is absent from the merged text is not carried forward.

Sync order, pull-side negotiation (`haveAssetHashes`), the GraphQL fields that carry blobs, and HTTP serving of hosted assets are defined in protocol §5.

## 23.6 Bundle Format

When packing a `.verso` bundle (Section 22), `asset-blobs/` MUST be included in the archive if any assets are tracked (see Section 22.2 for the full archive structure). Asset working copies are NOT archived; they are reconstructed on unpack from the blob cache, the same way `<stem>.md` is reconstructed from the head content blob.

Bundle creation uses the same transfer scopes as sync (Section 23.5; in the CLI, `verso pack --assets <mode>`, CLI §14.1), applied to the local blob cache rather than to a receiver: `all` (default) includes every locally cached blob, `recent:<N>` includes blobs referenced by the N revisions nearest HEAD (with the same lexicographic-`rev_id` tiebreak defined in Section 23.5), and `head` includes only blobs referenced by the head revision. Implementations MUST verify that every blob referenced by every revision within the selected scope is present in `asset-blobs/` before writing, and abort otherwise (Section 22.5 step 1 applies the scope filter, not only HEAD's blobs). A cache thinned by an earlier `head`-scoped transfer or by garbage collection MUST cause bundle creation to abort — under any scope other than `head` — rather than silently produce a bundle that omits blobs its own manifest claims to include.

On unpack, every blob in the archive's `asset-blobs/` MUST have its SHA256 verified against its archive filename before being merged into the local cache; implementations MUST reject the archive if any blob fails this check, whether or not that blob is referenced by the restored HEAD revision. This applies uniformly to every blob in the archive, not only the ones HEAD's asset list restores to disk — an unreferenced or historical blob that fails verification would otherwise poison the content-addressed cache under a hash a later checkout would trust without re-checking. Blobs that pass verification are merged without overwriting existing entries (identical hashes mean identical bytes). Asset working copies are then restored from the cache according to the head revision's asset list (Section 22.6 step 7); entries that Section 23.9 doesn't allow to be written are skipped, and each restored file's hash MUST be verified against its list entry a second time at restoration, and implementations MUST abort and clean up on mismatch.

## 23.7 Status Reporting

Asset state is classified into the following categories, each defined against the **head revision's own asset list**, never against a directory listing of `assets_dirs`:

| Category | Definition |
|----------|------------|
| **new** | Referenced in the working copy Markdown, present on disk, not in the head revision's asset list |
| **modified** | In the head revision's asset list and in an assets directory, on-disk hash differs |
| **de-referenced** | In the head revision's asset list, no longer referenced by the working copy Markdown |
| **missing** | Referenced in the working copy Markdown, absent from disk, or not allowed to be read (Section 23.9) |

References are those that a commit looks at: in the working copy's canonicalized Markdown, to paths in scope (Section 23.3). An entry of the head revision is referenced if the Markdown references its path, whatever directory it is in. A file on disk is in none of these categories if it is not in HEAD's list, or differs from its entry there, and no commit would record that (Section 23.3): a file in no assets directory, a hidden one, or one that has the contents of an earlier revision and isn't written. Implementations SHOULD list such files apart from the categories. They MUST NOT count as uncommitted changes, for example when deciding whether a sync may replace the working copy.

Because multiple documents commonly share an assets directory (Section 23.1), a disk-scan definition would attribute one document's files to another; defining every category against the revision's own asset list avoids this. The CLI's `verso status` reports these categories (CLI §15.3).

## 23.8 Garbage Collection

Pruning old asset blobs reclaims disk space, but makes recovery of the pruned historical assets impossible. Pruning is always opt-in; blobs are never pruned automatically. A prune that retains the blobs referenced by the N revisions nearest HEAD selects them as defined for `recent:<N>` in Section 23.5 (breadth-first distance from HEAD, lexicographic `rev_id` tiebreak). The CLI's `verso gc` (CLI §15.4) offers this.

## 23.9 Constraints

- A commit records only assets in scope: in an assets directory, or already in the HEAD revision's asset list (Section 23.3). Subdirectories are permitted (e.g., `assets/figures/fig1.png`). It records new contents only for those in an assets directory.
- Implementations MUST NOT read an asset from the folders that hold their own data, and MUST NOT write one there, even if `assets_dirs` or a revision has the path. These are every file with a path segment that begins with `.verso`, compared in upper case as Unicode maps it (so `.VERSO` and `.verſo`, with U+017F, count too: some file systems take them for the same), and every file in the directory where the implementation keeps its state for the user (`~/.verso/`, or another one that the user set). This applies to the path as given and to the one after resolving symbolic links. A revision that has such a path is valid.
- Implementations MUST NOT allow paths containing `..` segments, absolute paths, the `:` character, or a line break (`LF`, `U+000A`, or `CR`, `U+000D`), on commit, in a sync payload, in a bundle, or on an HTTP request. On commit, this applies to the path after percent-decoding (Section 23.3). The `:` restriction keeps `path` unambiguous as the first field of the `asset:<path>:<hash>:<size>` preimage and storage-format line (Section 4.1.1). The line-break restriction exists for the same reason: both characters are legal in filenames on Unix, but the preimage and storage format are LF-delimited line-oriented text (Section 4.1.1, Section 4.1.2), so an unescaped line break in `path` would inject extra lines into the format or make the revision unparsable. At commit time a reference MUST additionally be in scope (Section 23.3); afterward the recorded asset list is the allowlist and no directory test is needed.
- Implementations MUST write an asset's file, or replace one, only if its path allows it. A revision can come from someone else, and a new file such as `.zshenv` or `.vscode/tasks.json` can run code. The path decides, and not who made the revision, wherever a file is written for an asset: on pull, sync, merge and unpack, and when extracting an old revision's assets. All of these MUST hold:
  - No segment of the path begins with `.`. Characters at the start of a segment that don't show, and that some file systems ignore, don't count: white space, control characters, U+00AD, U+061C, U+180E, U+200B to U+200F, U+202A to U+202E, U+2060 to U+206F, U+FE00 to U+FE0F and U+FEFF. No directory that the path leads to, by its real name on disk, begins with `.` either.
  - The path ends in `.` and one of these extensions, with ASCII letters in upper or lower case, and nothing after it (no `.`, space or other character): `png`, `jpg`, `jpeg`, `jfif`, `gif`, `webp`, `svg`, `avif`, `ico`, `bmp`, `apng`, `tif`, `tiff`, `heic`, `heif`, `jxl`, `mp4`, `m4v`, `webm`, `mkv`, `mov`, `ogv`, `mp3`, `m4a`, `wav`, `weba`, `ogg`, `oga`, `opus`, `flac`, `aac`.
  - It has no control character and no `\`.
  - It is not in one of the folders that hold the implementation's own data (above).

  An entry with another path MUST be skipped without failing the operation, and without trying it again later. Implementations SHOULD warn, with the path, unless the file is there with the recorded contents. The revision is valid and keeps its ID, and its blobs are stored, synced and packed as any others. The entry stays in later revisions as long as the text references it (Section 23.3): a file that wasn't written is **missing**, and not de-referenced.
- If one asset's file can't be written, implementations MUST still write the others, and SHOULD warn. They MAY try again later if the reason can go away, such as a full disk or a missing permission, but SHOULD NOT if the path is the reason: a name that is too long or that the file system doesn't allow, or a segment that is a file.
- Implementations MUST NOT create a file through a symbolic link, neither for an asset nor for `<stem>.md` (Section 6.5).
- A commit MUST NOT record a path containing the `\` character, and implementations MUST NOT write a file to such a path. `\` separates directories on Windows, so `a\..\b` would lead out of a directory there. Earlier versions of this section allowed it, so a revision that has such an entry is valid: implementations MUST accept it, and its blob, in a sync payload and in a bundle. They SHOULD warn that the file is not restored.
- Asset hashing operates on bytes. File I/O belongs in the CLI, not in `verso-core`, which is kept free of filesystem access so it continues to compile for `wasm32-unknown-unknown`.
- There is no maximum individual asset size defined here, but implementations MAY impose limits and SHOULD document them.
- Asset metadata is part of the revision object. Asset binary content is stored separately, content-addressed by hash, and is NOT included in `.verso.<stem>/objects/`.

---

# 24. Edge Cases and Invariants

## 24.1 Document Invariants

1. **Empty documents.** A root revision with empty content is valid.
2. **Acyclic history.** The revision graph is acyclic by construction (Section 7.4).
3. **Supplied revisions.** For revisions arriving via sync or bundles, reject on detection: more than 2 parents, duplicate parents, unsorted parents, non-canonical parent ids, or `rev_id` among its own `parents` (Section 7.4).

## 24.2 Comment/Suggestion Edge Cases

5. **Overlapping anchors.** Multiple comments MAY anchor to overlapping ranges. Each is re-anchored independently.
6. **Nested anchors.** A suggestion MAY exist within a comment's range. They are independent.
7. **Anchoring after LWW resolution.** If an anchor's text was replaced by LWW during merge, re-anchoring may fail and the anchor becomes ORPHANED. The original text remains accessible in the losing parent revision.
8. **Overlapping suggestions.** Applying one MUST mark overlapping pending suggestions as `not_applicable`.
9. **Document-level comments.** A comment is document-level if and only if `parent_comment_id` is `null` **and** `anchor` is `null` (Section 15.3). Always ATTACHED.

## 24.3 Merge and Size Edge Cases

10. **Disjoint histories.** No common ancestor → the merge is refused unless the user opts in, in which case the merge base is the empty document (Section 9.3.1).
11. **Concurrent pushes.** Server behavior is defined in protocol §8.
12. **Large documents.** Implementations SHOULD warn if content exceeds 10 MB.

---

# 25–26. CLI Reference and Workflow Summary

These sections moved to the [CLI Reference](verso-cli.md): §25 is now CLI §2–7, §10 and §11, and §26 is CLI §13. The `verso` client's commands, options, exit codes, and output are not part of the document format.

---

# Appendix A: Conformance Test Vectors

All SHA256 values are lowercase hexadecimal. String literals use `\n` for LF, `\r` for CR, `\xNN` for arbitrary bytes.

The examples in A.1, A.2, A.3 and A.5 are also in `spec/fixtures/`, as JSON that any language can run, with many more cases. `spec/fixtures/README.md` describes the files.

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

**Test 3c: Spaces-only line (retained as two spaces, not a §3.6 blank line)**
- Input: `a\n   \nb\n`
- Expected: `a\n  \nb\n`
- SHA256: `9221d5ee8e00249f835efb2afd2c2902f6a816cd9a4fad42e0ea055481b4c080`

**Test 3d: Spaces-only line breaks a blank-line run**
- Input: `a\n\n\n   \n\n\nb\n`
- Expected: `a\n\n\n  \n\n\nb\n` (neither run of two blank lines is collapsed)
- SHA256: `d75f19f0e7a5721363406ae59c9235db9cd2cf81e46f9eb56848c7dd292e80f2`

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

**Test 4a: Auto-resolve — Keep both into a blank-line base (Section 8.3.1 case 2)**
- Base: `\n` (the canonical empty document)
- Left (rev `aaa`, created_at `2026-01-01T00:00:00Z`): `Alpha line\n`
- Right (rev `bbb`, created_at `2026-01-02T00:00:00Z`): `Bravo line\n`
- Expected (auto-resolve on): `Alpha line\nBravo line\n` (keep both, lex-smaller rev first; no LWW)
- Expected (auto-resolve off): `Bravo line\n` (LWW, later timestamp wins)

**Test 4b: Auto-resolve — Keep both into a multi-line blank base**
- Base: `# A\n\n\n# B\n`
- Left (rev `aaa`): `# A\nleft text\n# B\n`
- Right (rev `bbb`): `# A\nright text\n# B\n`
- Expected (auto-resolve on): `# A\nleft text\nright text\n# B\n`

**Test 4c: Blank-line base, one side whitespace only (Section 8.3.1 case 2 does not apply)**
- Base: `\n`
- Left (rev `aaa`): `  \n` (two-space hard break)
- Right (rev `bbb`): `Bravo\n`
- Expected (auto-resolve on): `Bravo\n` (whitespace-only conflict, Section 8.3.2)

**Test 4d: Blank-line base, partial overlap**
- Base: `# A\n\n\n\n# B\n`
- Left (rev `aaa`): `# A\nL\n\n\n# B\n` (replaces the first blank line only)
- Right (rev `bbb`): `# A\nR\n# B\n` (replaces all three)
- Expected (auto-resolve on): `# A\nL\n\n\nR\n# B\n` (left's text for the region keeps the two blank lines it left alone)

**Test 4e: Blank-line base, one side a contiguous block of the other (Section 8.3.1 case 2 does not apply)**
- Base: `\n`
- Left (rev `aaa`): `# Title\n`
- Right (rev `bbb`): `# Title\n\nBody\n`
- Expected (auto-resolve on): `# Title\n\nBody\n` (superset, Section 8.3.4)

**Test 4f: Blank-line base, edits that only touch (no region, no auto-resolution)**
- Base: `\n`
- Left (rev `aaa`): `\nAlpha\n` (keeps the blank line, inserts after it)
- Right (rev `bbb`): `Bravo\n` (replaces the blank line)
- Expected (auto-resolve on or off): `Bravo\nAlpha\n` (the edits touch at the end of line 1 but do not overlap, so each side's change applies on its own in document order; no resolution is counted)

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

**Test 6a: Auto-resolve — Words inserted before a replaced word (Section 8.3.3)**
- Base: `a b c\n`
- Left (rev `aaa`): `a X c\n`
- Right (rev `bbb`): `a new b c\n`
- Expected (auto-resolve on): `a new X c\n` (insertion first; the same if Left is `bbb` and Right is `aaa`)

**Test 6b: Auto-resolve — Words inserted before a deleted word (Section 8.3.3)**
- Base: `a b c\n`
- Left (rev `aaa`): `a c\n`
- Right (rev `bbb`): `a new b c\n`
- Expected (auto-resolve on): `a new c\n` (the deletion holds; the same if Left is `bbb` and Right is `aaa`)

**Test 6c: Auto-resolve — Different words inserted at the same place (Section 8.3.3)**
- Base: `a b c\n`
- Left (rev `aaa`): `a one b c\n`
- Right (rev `bbb`): `a two b c\n`
- Expected (auto-resolve on): `a one two b c\n` (lex-smaller rev's insertion first; `a two one b c\n` if Left is `bbb` and Right is `aaa`)

**Test 6d: Auto-resolve — The same words inserted by both sides (Section 8.3.3)**
- Base: `a b c d\n`
- Left (rev `aaa`): `a new b c D\n`
- Right (rev `bbb`): `a new b C d\n`
- Expected (auto-resolve on): `a new b C D\n` (the insertion is made once; the same if Left is `bbb` and Right is `aaa`)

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

**Test 9: Edit distance cap (Section 8.2.1)**

Base is the 3,000 lines `line 0\n` through `line 2999\n`. Left (revision `aaa`, earlier `created_at`) replaces lines `line 0` through `line {N-1}` with `new 0` through `new {N-1}`. Right (revision `bbb`, later `created_at`) replaces only `line 2999` with `last`.

- N = 1000 (edit distance 2,000, not over the cap): both edits are applied. Output is `new 0` through `new 999`, `line 1000` through `line 2998`, `last`. LWW resolutions: 0.
- N = 1001 (edit distance 2,002, over the cap): output is Right's entire text, `line 0` through `line 2998`, `last`. LWW resolutions: 1.
- N = 3000 with Right equal to Base: output is Left's entire text. LWW resolutions: 0.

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

**Test 6: Part of a longer number — STALE**
- Old: `Cost: $10\n`
- New: `Cost: $100\n`
- Anchor: `{start: 7, end: 9, exact: "10", prefix: "Cost: $", suffix: ""}`
- Step 1 matches and the prefix fits, but the end of the match is newly inside a word (Section 14.7).
- Result: STALE at [7, 9)

**Test 7: Both sides changed — STALE**
- Old: `Total: 10 units.\n\nCost: 20 dollars.\n`
- New: `Total: 20 units.\n\nCost: 30 dollars.\n`
- Anchor: `{start: 24, end: 26, exact: "20", prefix: "Cost: ", suffix: " dollars."}`
- Step 1 fails. Step 2: one occurrence at offset 7. The text before it doesn't end with `Cost: `, and the text after it doesn't begin with ` dollars.`
- Result: STALE at [7, 9)

**Test 8: Table with other column widths**
- Old: `| a | b |\n| - | - |\n| x | 5 |\n| y | 5 |\n`
- New: `| a   | b |\n| --- | - |\n| x   | 5 |\n| y   | 5 |\n`
- Anchor: `{start: 36, end: 37, exact: "5", prefix: "| a | b |\n| - | - |\n| x | 5 |\n| y | ", suffix: " |"}`
- Step 1 fails. Step 1b (Section 14.8): the normal form of the table is `|a|b|\n|---|-|\n|x|5|\n|y|5|`, with two occurrences.
- First occurrence: the rows above, the cells before (`|x|` instead of `|y|`) and the rows below have changed, and the cells after say nothing. It is doubtful.
- Second occurrence: the rows above, the cells before and the rows below (none) fit, and the cells after say nothing.
- Result: ATTACHED at [44, 45)

**Test 9: Edits in several revisions**
- Old: `The cost is 20 dollars now.\n`
- Comment anchor: `{start: 12, end: 14, exact: "20", prefix: "The cost is ", suffix: " dollars now."}`
- `The cost to 20 dollars now.\n`: ATTACHED at [12, 14). The prefix doesn't fit any more, so a new anchor is stored (Section 14.9), with the prefix `The cost to `.
- Then `The cost to 20 euros now.\n`: ATTACHED at [12, 14), as the new prefix fits. A new anchor is stored again, with the suffix ` euros now.\n`.
- Then `The cost to 200 euros now.\n`: STALE. The stored anchor doesn't change.
- Then `The cost to 200 euros now.\n\nMore.\n`: STALE, for the same reason: with the suffix `0 euros now.`, it would be ATTACHED.
- Then `The cost to 20 euros now.\n\nMore.\n`: ATTACHED at [12, 14).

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

Note Test 1 and Test 2 share contributor, `created_at`, and body, and differ only in `<parent_comment_id>`; the distinct expected IDs confirm the field is load-bearing in the preimage (see §4.4).

---

# Appendix B: Security Considerations

## B.1 Content Integrity

Revision IDs are SHA256 hashes providing strong integrity guarantees. Implementations MUST verify stored objects match their `rev_id` on read and MUST verify `content-hash` matches stored content. Bundle imports MUST verify all hashes.

## B.2 Contributor Identity

Self-asserted (Section 5.4). MUST NOT be trusted for authorization. Implementations SHOULD warn on unexpected contributor changes. Future versions MAY add Ed25519 signing.

## B.3 Content Injection

- No conflict markers are emitted in merge output, eliminating marker injection as a concern.
- `<!-- verso:` patterns in user content MUST be escaped (insert U+200B after `<!--`).
- JSON in comments.jsonl MUST be validated against schemas before processing.

## B.4 Denial of Service

- Deep DAGs: implementations MUST use iterative algorithms for traversal.
- Large documents: SHOULD enforce configurable limits (recommended 10 MiB).
- Circular references: acyclicity follows from content-addressing (Section 7.4). On import, implementations MUST apply the Section 7.4 parent checks to supplied revisions.
- Myers diff worst-case: implementations MUST apply the fixed edit distance cap in Section 8.2.1 when merging. The cap covers line diffs only; word-level diffs (Section 8.3.3) stay quadratic in the length of a single heavily rewritten line.

## B.5 Transport Security

Moved to protocol Appendix A.

## B.6 Privacy

- Revision history is immutable — committed content cannot be retroactively removed.
- Bundle export includes full history by default.
- Contributor identities (name, email, agent name) are permanently recorded in `contributors.jsonl` and transmitted.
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

A verso document carries three kinds of version identifier. They version different things:

| Identifier | Where | Current | What it versions |
|------------|-------|---------|------------------|
| `spec_version` | `config.toml` (Section 6.3) | `"1.0"` | The format version: everything this document defines, except the bundle container |
| `format_version` | Bundle `manifest.json` (Section 22.3) | `"1.1"` | The bundle container: archive layout, compression, and manifest fields |
| ID prefixes | First line of the ID preimage of a revision, comment, or suggestion | `verso-rev-v1` (Section 4.1.1), `verso-comment-v1` and `verso-suggestion-v1` (Section 4.4) | How the IDs of that kind of object are computed |

- `format_version` does not track `spec_version`. A bundle at `format_version` `"1.1"` holds a document at `spec_version` `"1.0"`, and either can change without the other.
- A new ID prefix always comes with a new major format version. The reverse does not hold: only the categories marked in the table below need a new prefix, for each affected kind of object that has one.
- Only `verso-rev-v1` is stored with its object, as the first line (Section 4.1.2). Comment and suggestion records (Sections 4.2 and 4.3) store the resulting ID but not the prefix.
- Contributor IDs (Section 5.1.1) have a preimage but no prefix.

The format version is `MAJOR.MINOR`:

- **Major:** Breaking changes. An implementation of the earlier version could misread a document written under the new one, reject it, or compute a different result from it. Relaxed validation is the one exception, described below the table.
- **Minor:** Backward-compatible additions: new config keys, and new optional fields that are outside every ID preimage and that implementations of the earlier version can ignore and preserve.

Breaking changes fall into these categories:

| Category | Breaking when | Version that changes | New ID prefix |
|----------|---------------|----------------------|---------------|
| Hashing | The same content or metadata yields a different ID, including through a change to canonicalization (Section 3); or an ID preimage gains a field or line, even an optional one (Sections 4 and 5.1.1) | Format, major | Required, where the kind has one |
| Serialization | Existing objects no longer parse, or are written with different bytes; or an implementation of the earlier version cannot parse an object written under the new one, or loses data from it (Section 4) | Format, major | Required, where the kind has one |
| Merge semantics | The same parents merge to different content or metadata (Sections 8–12) | Format, major | Required |
| Re-anchoring | The same anchor and content yield a different position or state (Sections 13–14) | Format, major | No |
| On-disk store layout | An implementation of the earlier version cannot find, read, or safely write the store (Section 6) | Format, major | No |
| Validation strictness | Data that implementations were allowed to accept must now be rejected | Format, major | No |
| Bundle container | An implementation of the earlier version cannot unpack the bundle (Section 22) | Bundle `format_version`, major | No |
| Wire protocol | A client and server on either side of the change cannot sync | Sync Protocol, major (Appendix D.4) | No |

An optional addition to an ID preimage is breaking even though existing objects keep their bytes and IDs. An implementation of the earlier version does not know about the addition, so it computes a different ID from the same data. Two additions of this kind were made during the 1.0 draft, so neither changed a version (Appendix D.5): the `asset:` lines of a revision (Section 4.1.1), which kept `verso-rev-v1`, and the `agent` name in a contributor ID (Section 5.1.1).

How an implementation of the earlier version can detect a hashing or serialization change depends on the kind of object:

- **Revisions:** it finds a prefix it does not recognize and rejects the object (Appendix D.2).
- **Comments, suggestions, and contributors:** nothing in the record shows the change. A new comment or suggestion prefix keeps IDs computed under the two versions distinct, but a reader cannot tell from the ID which prefix produced it. The only signal is the major version in `spec_version`, which this document does not require a reader to check.

As an exception, relaxing validation, such as reserving another contributor identity (Section 5.5), is a minor change, even though an implementation of the earlier version can reject documents that rely on it.

## D.2 Forward Compatibility

1. Implementations MUST reject unrecognized serialization prefixes.
2. Unknown JSON fields SHOULD be warned about but MUST be preserved.
3. New optional fields MAY be added in minor versions, if they are outside every ID preimage (Appendix D.1).

## D.3 Bundle Compatibility

These rules apply to the bundle `format_version`, not to `spec_version`.

1. Reject bundles with unsupported major version.
2. Attempt to read bundles with higher minor version, ignoring unknown fields.

Bundle version 1.1 changed the container from ZIP to tar+zstd. That was an incompatible change made during the draft, and by these rules it should have been a new major version. A 1.0 implementation cannot read a 1.1 bundle, and implementations of this document are not expected to read 1.0 bundles.

## D.4 Companion Documents

The [Sync Protocol](verso-protocol.md) and [CLI Reference](verso-cli.md) carry their own version numbers. A change to either does not change `spec_version`, and a change to this document does not by itself change theirs. The Sync Protocol's version follows the same `MAJOR.MINOR` rule: a change that stops existing clients and servers from syncing is major.

## D.5 Drafts and Revisions

The header of this document carries two markers. **Format version** is the `spec_version` that conformant documents record. **Document revision** identifies the text of this document, once the format version is frozen. Correcting or clarifying the text then makes a new revision without changing the format version. All drafts carry the same marker, "1.0 draft"; to refer to a particular one, use its commit in the source repository or the last entry in its `CHANGES.md`.

Format version 1.0 is a **draft** until the first release of the reference implementation, v0.1.0. Every change made to the draft is part of 1.0, including changes that Appendix D.1 would class as breaking, and none of them changes `spec_version`. An implementation of one draft might not interoperate with an implementation of another. At the release 1.0 is frozen, the document revision changes from "1.0 draft" to "1.0" with a date, and Appendix D.1 applies to every later change.

`spec_version` stays `"1.0"` throughout the draft because no earlier version was ever frozen for it to be distinguished from. A different value would not protect older implementations either: this document does not require a reader to compare `spec_version` with the versions it supports.

Changes to this document are recorded in `CHANGES.md`, in the same directory of the source repository. It is a separate file so that a revision of this document does not have to contain its own description.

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

[sync]
auto_push = true

[remotes]
origin = { url = "https://example.com", doc_id = "DOC_ID" }
```

| Section | Key | Type | Default | Description |
|---------|-----|------|---------|-------------|
| (root) | `spec_version` | string | REQUIRED | Format version (Appendix D.1) |
| `[document]` | `assets_dirs` | list of strings | `["assets"]` | Paths to asset directories, relative to the working copy location (Section 23.1). The singular `assets_dir` string key is accepted as a deprecated alias for a one-element list. |
| `[defaults]` | `message_required` | boolean | `true` | Require commit messages |
| `[merge]` | `auto_resolve` | boolean | `true` | Enable auto-resolution of merge conflicts (Section 8.3) |
| `[sync]` | `auto_push` | boolean | `true` | Whether background sync may push (protocol §2.2). `false` keeps revisions, comments and suggestions local until an explicit push. |
| `[sync]` | `excluded` | boolean | `false` | `true` keeps the local daemon from syncing the document at all (protocol §2.2). A sync, push or pull the user asks for in another way still works. |
| `[remotes]` | `<name>` | inline table | — | Remote configuration. Each key is a remote name matching `[a-zA-Z0-9_-]+`. Value is an inline table with `url` (string, server base URL; SHOULD be HTTPS, see Section 6.3) and optional `doc_id` (string, server-assigned document ID required for sync operations such as push/pull) and `auto_push` (boolean, overrides `[sync] auto_push` for this remote). The `doc_id` field MAY be omitted until after `verso share` or equivalent initial sync. |

The `[author]` section is NOT part of the document format. Author identity is resolved from environment variables, global config (`~/.verso/config.toml`), or git config, and implementations MAY cache the result here (see CLI §8).

Vendor extensions SHOULD use `[x-vendorname]` sections. Unknown sections MUST be preserved, and so MUST unknown keys at the top level, in known sections and in remotes, except those of a remote that is removed. Comments SHOULD be preserved.

---

# Appendix F: Design Rationale

This appendix documents key design decisions with brief rationale to help contributors, implementers, and reviewers understand why choices were made. (Note: Appendix C is already used for Related Work, so this appendix is placed at F. External references to "Appendix C Design Rationale" refer to this appendix.)

## F.1 Why diff3, not CRDTs

verso uses three-way merge (diff3) rather than CRDTs for DAG-level conflict resolution. diff3 is simpler to implement correctly, produces diffs that are natural to review, and deterministically detects and reports genuine conflicts while still producing a clean merge result resolved via last-writer-wins (LWW). CRDTs silently resolve conflicts, which is appropriate for real-time collaboration but undesirable when the goal is reviewed, deliberate document evolution. (CRDTs may still be used internally for optional live editing sessions — see protocol §7.1 — but they do not participate in the revision DAG.)

## F.2 Why no explicit branches or refs

verso operates at single-document scope, where named branches add overhead without proportional benefit. A multi-head DAG with merge is sufficient — any revision can serve as a branch tip, and the DAG structure captures all divergence and convergence history. This avoids ref management, naming conflicts, and ref-update protocols.

## F.3 Why JSONL append-only storage

Comments and suggestions are stored in append-only JSONL files with last-record-wins semantics. This provides crash durability (partial writes corrupt at most one record), human readability (files can be inspected with standard text tools), and grep-friendly debugging. No custom binary format is needed, and the format is trivial to parse in any language.

## F.4 Why fixed re-anchoring thresholds

Re-anchoring uses fixed similarity thresholds (0.92 for ATTACHED, 0.80 for STALE) rather than configurable values. Determinism requires all implementations to produce identical anchoring outcomes, which is only possible when thresholds are constants in the specification. See Section 14 for the full re-anchoring algorithm.

## F.5 Wire protocol

Moved to protocol Appendix B.1.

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

The original design tracked assets in a mutable metadata table and retained only the current version of each file — updating an image and committing replaced the previous bytes permanently. This kept the store small and avoided accumulating binary history in a format built for text. The cost was a class of content, every diagram and screenshot and figure, for which committing was destructive and unrecoverable, inside a format whose central promise is deterministic revision history: a revision pinned the prose exactly and then pointed at whatever happened to be in the assets directory at read time, so the same `rev_id` could render differently on two machines.

Retention is the default because losing data silently is worse than using disk. Content-addressed storage makes the common case inexpensive — a blob recurring across many revisions is stored once, and carrying an unchanged asset forward costs nothing — but that is a secondary benefit, not the justification. A document format that quietly discards the previous version of a figure has failed at the thing it exists to do, and the remedy for a store that grows too large is an explicit, opt-in `verso gc --assets` (Section 23.8), not silent overwriting.

## F.12 Why the asset list is in the revision ID preimage

A revision ID names a complete document state. Were the asset list recorded alongside the revision but excluded from the preimage, two revisions with identical prose and different images would share an ID, and replacing a diagram without touching the text would produce no new revision at all. Including the list also makes asset-only commits well-defined: `content-hash` unchanged, `asset:` lines differing, ID differing (Section 23.4).

A revision with no assets contributes no `asset:` lines, so its preimage is byte-identical to one written before asset lines existed, and every revision ID predating this change is stable. The `size` field is redundant with `hash` for identity under the standard assumption that SHA256 is collision-resistant — finding two distinct byte sequences with the same digest is considered computationally infeasible, not mathematically impossible — and is included only so the preimage remains exactly the storage-format prefix, as it is for every other field except `created_at` (see F.6).
