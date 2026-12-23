# Assets Spec

> **Implemented.** This is the plan as written before the work, kept for its reasoning. Where it differs from the code or `spec/`, those are right.

## Overview

verso documents MAY include binary assets (images, diagrams, etc.) referenced by the Markdown content. Assets are stored as ordinary files in an assets directory alongside the working copy. Asset metadata is embedded in revision objects, so the complete state of a document — text and assets — is captured atomically in every revision.

Asset blobs are stored locally in a content-addressed cache (`.verso.<stem>/asset-blobs/`) and retained indefinitely. Every version of every asset you have committed remains recoverable. Sync and bundles include the full blob history by default, so a recipient can visit any past revision and see it as it was. A leaner transfer that omits some or all historical blobs is available as an explicit opt-in.

## Directory Layout

```
my-notes/
  notes.md
  assets/
    diagram.png
    photo.jpg
  .verso.notes/
    asset-blobs/
      a1b2c3d4e5f6...    # current diagram.png
      f6e5d4c3b2a1...    # current photo.jpg
      0011aabb2233...    # previous version of diagram.png (retained)
    ...
```

Asset working copies live in one or more directories given by `[document] assets_dirs` in `config.toml`, a list defaulting to `["assets"]`, each resolved relative to the working copy file's location. Implementations MUST NOT store asset working copies inside `.verso.<stem>/`.

> **Migration:** the singular `assets_dir` string is accepted as a deprecated alias equivalent to a one-element list, so existing stores keep working. `verso migrate` SHOULD rewrite it.

### `assets_dirs` is a commit-time scope, and nothing more

This is the load-bearing rule for the whole config key. `assets_dirs` tells the commit scanner **which references to treat as assets**. It is read at commit time and nowhere else. Once a revision records an asset entry, **the recorded `path` is authoritative** for every operation afterward — `verso status`, unpack restoration, bundle contents, and the HTTP serve route all resolve through the revision's asset list, never through config.

Two consequences follow, and both are the reason for the rule:

**Changing `assets_dirs` is safe and requires no history rewrite.** Recorded paths carry their directory prefix and sit inside the revision ID preimage, so they are immutable by construction. If config were consulted downstream, renaming `assets` to `media` would leave every past revision pointing at a directory the implementation no longer believes in — an unresolvable divergence, since the paths cannot be rewritten without changing every revision ID. Because config is read only by the scanner, a change affects future commits only and older revisions keep restoring exactly where they always did.

**Recorded paths MUST retain their directory prefix** (`assets/diagram.png`, not `diagram.png`). The prefix is what lets a path disambiguate between multiple configured directories and what lets unpack place a file without consulting config. Stripping it would reintroduce the coupling this rule removes.

> **Implementation note:** `scan_asset_references` (`crates/verso-core/src/objects.rs:401`) hardcodes the literal `assets/` in both of its regexes, so the existing `assets_dir` key has never actually reached the scanner — configuring anything other than `assets` finds nothing. The scanner MUST be driven from the configured list.

Multiple documents in the same directory MAY share an assets directory, and this is the default since every document defaults to `["assets"]`. Each document maintains its own blob cache in its own store and tracks only the assets its own Markdown references. An asset unreferenced by one document may be actively referenced by another in the same directory — implementations MUST NOT treat the contents of an assets directory as belonging to any single document.

## Revision Metadata

Each revision object includes an `assets` field: a sorted list of asset entries describing every asset referenced at that revision. The list is sorted lexicographically by `path`.

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `path` | string | Yes | Relative path from the document root (e.g., `"assets/diagram.png"`) |
| `hash` | string | Yes | Lowercase hex SHA256 of the file contents |
| `size` | integer | Yes | File size in bytes |

There is no `updated_at` field. Ordering comes from the revision's own `created_at`; a per-entry timestamp would be an artifact of the superseded last-writer-wins model, and hashing one would make two identical commits produce different revision IDs (see Rationale, and spec §F.6).

> **Implementation note:** `AssetEntry` in `crates/verso-core/src/objects.rs` currently carries an `updated_at` field left over from the `assets.jsonl` model. It MUST be removed.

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

Asset lines appear after `content-hash` and before `created-at`, sorted lexicographically by path.

### Revision ID Computation

The `assets` field MUST be included in the revision ID hash preimage. After the `content-hash` line, each asset contributes a line of the form:

```
asset:<path>:<hash>:<size>\n
```

sorted lexicographically by path.

Two properties follow, and both are load-bearing:

**Backward compatibility.** A revision with no assets contributes no `asset:` lines. Its preimage is therefore byte-identical to format version 1.0, and every revision ID predating this change is stable. Implementations SHOULD carry a test asserting this directly — it is the compatibility guarantee for every document in existence.

**The preimage remains exactly the storage-format prefix.** `size` is redundant with `hash` for identity purposes: no two distinct byte sequences share a hash. It is included in the preimage anyway so that the hash preimage and the serialized revision stay one format rather than two, as they are for every field except `created_at`. The redundancy is harmless — `size` is a function of the hashed content, so it cannot vary independently the way a timestamp can.

## Auto-Detection on Commit

`verso commit` MUST scan the working copy for Markdown image and link references pointing to paths under the assets directory. Three reference forms are recognized:

- Markdown image syntax: `![...](assets/...)`, with an optional `./` prefix
- Markdown link syntax: `[...](assets/...)`, with an optional `./` prefix
- HTML img tags: `<img ... src="assets/...">`, single or double quotes

For each referenced path that exists as a file in the assets directory:

1. Compute the SHA256 hash of the file contents.
2. Write the blob to `asset-blobs/<hash>` if not already present.
3. Record the path, hash, and size as an asset entry on the new revision.

If a referenced asset file does not exist on disk, implementations SHOULD warn but MUST NOT fail the commit.

The asset list is **derived** from the references in the committed content. It is not a manifest the user curates, and there is no `verso asset add` or `verso asset rm`.

### De-referenced Assets

When a commit removes the last reference to an asset, the new revision's asset list simply omits it. This is non-destructive: the prior revision's list still names the asset, and its blob is retained, so it remains recoverable through history.

`verso commit` MUST NOT report this. De-referencing an asset is a visible, first-party edit — the author just deleted the line — and announcing it would restate the user's own action. Compare an orphaned comment anchor, which verso *does* warn about at commit time: that is an invisible side effect on someone else's annotation, which is why it earns an interruption and this does not.

The standing condition is reported by `verso status` instead (see Status Output).

## Deriving Asset History

Because every revision snapshots the full asset list, asset history is derived by walking the revision DAG — no separate log file is needed.

`verso log` SHOULD display asset changes inline with revision history when assets have changed:

```
abc1234  2026-03-13 11:00 UTC  "Updated conclusions with new diagram"
  by Jane Doe <jane@example.com>
  assets: +assets/diagram-v2.png (25.1 KB), -assets/diagram.png, ~assets/photo.jpg (102.4 KB)

def5678  2026-03-10 14:30 UTC  "Initial draft"
  by Jane Doe <jane@example.com>
  assets: +assets/diagram.png (24.1 KB), +assets/photo.jpg (100.0 KB)
```

Asset change indicators: `+` added, `-` removed, `~` modified (same path, different hash).

`verso diff rev1 rev2` SHOULD report asset differences alongside text diffs:

```
Assets:
  added:    assets/diagram-v2.png (25.1 KB)
  removed:  assets/diagram.png
  modified: assets/photo.jpg (100.0 KB → 102.4 KB)

--- a/document.md
+++ b/document.md
...
```

### Asset-Only Commits

If the Markdown content has not changed but referenced assets have (new, modified, or removed), `verso commit` MUST still create a new revision. The `content-hash` will be unchanged, but the asset lines will differ, producing a new revision ID.

## Sync

Assets travel with revisions. During push/pull:

1. Push/pull revision objects (which now include asset metadata).
2. Transfer asset blobs the receiver does not already have (see Transfer Scope).
3. Sync comments and suggestions.
4. Re-anchor all comments/suggestions to the new local HEAD.

### Content-Addressed Blob Storage

Asset blobs are stored locally in `.verso.<stem>/asset-blobs/<hash>`, where `<hash>` is the lowercase hex SHA256 of the file contents. Blob filenames have no extension — the path from the revision's asset list provides the original filename.

**Local retention:** blobs are retained indefinitely. Every blob committed locally or received via sync remains in the cache. Any revision's assets can be reconstructed as long as the blobs have not been explicitly pruned (see Garbage Collection), which is the only way to lose asset history.

### Transfer Scope

By default, sync transfers **all** blobs the receiver lacks, not merely those referenced by the new head. A recipient who pulls a document can therefore check out any revision in its history and see the assets as they were at that revision. Transferring only the current revision's blobs would leave history nominally present — the revision objects name the assets — but unviewable, which is the failure this model exists to avoid.

Blobs are transferred by hash. The protocol MUST support a `have_asset_hashes` field listing hashes the receiver already holds, so the sender skips blobs already present. This is independent of transfer scope: the same image recurring across many revisions transfers once, and previously received blobs are never re-fetched.

An explicit `--assets <mode>` option MAY narrow the scope:

| Mode | Meaning |
|------|---------|
| `all` | Default. Every blob the receiver lacks. |
| `recent:<N>` | Blobs referenced by the N revisions nearest HEAD in the revision graph, where nearness is breadth-first distance following all parent edges — the same traversal `verso log` already uses. |
| `head` | Only blobs referenced by the new head. |

`head` produces a transfer whose history is present but not viewable; implementations SHOULD say so when it is used. There is deliberately no mode that omits the head's own blobs, since the result would be broken by construction.

`recent:<N>` is deliberately defined by graph distance rather than by timestamp. "Most recent" read chronologically would require ordering by `created_at`, which is not reliable across replicas until canonicalized (§F.6, §8.3.5), so two replicas holding equally valid timestamps for the same DAG could compute different blob sets for the same request. Graph distance is deterministic from the DAG alone. Note that transfer scope is a bandwidth control, not a format property: narrowing it only limits which revisions the receiver can view, and never changes a revision ID or the outcome of a merge.

### Merge

3-way asset merge uses the same logic as revision merge, applied to the asset lists:

- **Both sides unchanged:** keep as-is.
- **One side changed:** take the changed side.
- **Both sides changed same asset to same hash:** no conflict.
- **Both sides changed same asset to different hashes:** conflict. Resolve by Last-Writer-Wins exactly as spec §8.3.5 defines it for text, and report the conflict to the user. Both of §8.3.5's safeguards apply and neither is optional: `created_at` MUST first be canonicalized to the earliest value seen for that `rev_id`, since replicas can legitimately hold different timestamps for the same revision; and if the canonical timestamps are equal, the side with the **lexicographically smaller** `rev_id` wins. Comparing raw `created_at` values would reintroduce precisely the clock-skew divergence §F.6 exists to prevent.
- **One side added, other didn't:** include the addition.
- **One side removed, other didn't change:** accept the removal.
- **One side removed, other modified:** conflict. Report to user; default to keeping the modified version.

Because both sides' blobs are retained, an asset merge conflict never destroys either version — the discarded hash remains in the cache and is named by its own revision.

**How this coexists with derivation.** The asset list is derived from references, and a merge revision is no exception: the *set of paths* comes from scanning the merged Markdown, exactly as for an ordinary commit. The 3-way list merge above resolves only the remaining question — which *hash* a path takes when both sides changed it — because a text scan yields paths, not content. A path that survives the list merge but is absent from the merged text is therefore not carried forward; derivation is authoritative for membership, list merge for hash selection. Without this split the two mechanisms contradict each other, and a merge could produce a list entry the merged document never references.

### Reconstructing Assets at a Revision

`verso show <rev> --assets` SHOULD extract the assets for a given revision into a temporary or specified directory, using the blob cache. For each entry in the revision's asset list, copy `.verso.<stem>/asset-blobs/<hash>` to the appropriate path. If a blob is missing (pruned), the implementation MUST report which assets are unavailable.

This enables workflows like: "show me what the diagram looked like 5 revisions ago."

### Garbage Collection

`verso gc` SHOULD support pruning old asset blobs to reclaim disk space:

- `verso gc --assets` — remove all blobs not referenced by HEAD. This makes historical asset recovery impossible.
- `verso gc --assets --keep-recent <N>` — retain blobs referenced by the N most recent revisions on the current branch.

Implementations MUST warn the user before deleting blobs and report the space reclaimed. Garbage collection is always opt-in — blobs are never pruned automatically.

Note that "de-referenced" and "collectible" are different sets. A blob no longer referenced by HEAD is still reachable from the revision that referenced it, so it is not garbage under the retention rule above; `gc --assets` is a deliberate, destructive narrowing of history, not a cleanup of waste.

### Push/Pull API Changes

The current server exposes push and pull as GraphQL mutations; the field names below are the substance regardless of transport.

**Push** — revision objects now include asset metadata. Add an `asset_blobs` field for binary content:

```json
{
  "new_head": "<rev_id>",
  "objects": [],
  "comments": [],
  "suggestions": [],
  "have_asset_hashes": ["f6e5d4..."],
  "asset_blobs": [
    {
      "hash": "a1b2c3...",
      "size": 24680,
      "content": "<base64_encoded_bytes>"
    }
  ]
}
```

**Pull** — add `asset_blobs` to the response. The request SHOULD include `have_asset_hashes` (list of hex strings) so the server omits blobs already held by the client.

The server stores blobs keyed by hash. It MUST NOT merge assets by path or by timestamp: blobs are immutable and content-addressed, so a hash either is or is not present. Path-keyed last-writer-wins is a vestige of the superseded model.

### Serving Assets Over HTTP

A hosted document's assets MUST be reachable over HTTP so that images render in a shared document. A request path is looked up **in the head revision's asset list** to obtain a blob hash, and served with a `Content-Type` derived from the path's extension. A path absent from that list is a 404.

The server does not consult `assets_dirs` and does not need to: the asset list is an exact allowlist of paths this revision recognizes, so a lookup miss is the whole access-control check. This is stricter than a directory-prefix test, which would serve any file that happened to sit under the right folder.

## Bundle Format

The bundle archive (spec §22.2) is flat store contents. `asset-blobs/` is included when assets are tracked:

```
manifest.json
config.toml
HEAD
objects/
  <sha256>
  ...
comments.jsonl
contributors.jsonl
asset-blobs/
  a1b2c3...
  f6e5d4...
  0011aa...
```

Asset working copies are not archived. They are reconstructed on unpack from the blob cache, the same way `<stem>.md` is reconstructed from the head content blob.

By default `verso pack` includes **all** locally cached blobs, so the recipient can check out any revision in the bundle and see its assets. `verso pack --assets <mode>` accepts the same modes as sync (`all`, `recent:<N>`, `head`).

Asset-blob entries SHOULD be written in sorted order by filename, consistent with §22.2's requirement for deterministic archive layout.

> **Implementation note:** `cmd_pack` writes an explicit list of archive entries rather than walking the store directory, so `asset-blobs/` requires explicit inclusion — it will not appear as a side effect of blobs existing.

On pack, implementations MUST verify that every blob referenced by the head revision's asset list is present in `asset-blobs/` before writing, and abort otherwise (spec §22.5 step 2).

On unpack, blobs in the archive are merged into the local cache; existing blobs are not overwritten, since identical hashes mean identical bytes. Asset working copies are then restored from the cache according to the head revision's asset list (spec §22.6 step 7). If an asset working copy already exists, the same "warn but do not overwrite" rule applies as for the working copy, including under `--force`. Each restored file's hash MUST be verified against its list entry; on mismatch, implementations MUST abort and clean up.

## Status Output

`verso status` reports asset state relative to the head revision's asset list:

| Category | Definition |
|----------|------------|
| **new** | Referenced in the working copy Markdown, present on disk, not in the head revision's asset list |
| **modified** | In the head revision's asset list, on-disk hash differs |
| **de-referenced** | In the head revision's asset list, no longer referenced by the working copy Markdown |
| **missing** | Referenced in the working copy Markdown, absent from disk |

Every category is defined against the **head revision's asset list**, never against a directory listing of `assets_dirs`. Because multiple documents share an assets directory by default, a disk scan would attribute another document's files to this one: in this repository, `examples/` holds four documents and one shared `examples/assets/`, so a disk-scan definition would report `architecture.png` and `architecture.svg` against `essay.md`, which references neither.

```
On revision: abc1234
Contributor: Jane Doe <jane@example.com>

Working copy: modified

Assets:
  new:            assets/diagram.png (24.1 KB)
  modified:       assets/photo.jpg (100.0 KB)
  de-referenced:  assets/old-image.png (still in history)
  missing:        assets/chart.svg (referenced but not on disk)
```

## Rationale

This section is the source for a spec Appendix F entry.

### Why assets are versioned

The original design (spec §23, format version 1.0) tracked assets in a mutable `assets.jsonl` table and retained only the current version of each file — updating an image and committing replaced the previous bytes permanently. This kept the store small and avoided accumulating binary history in a format built for text. The cost was a class of content, every diagram and screenshot and figure, for which committing was destructive and unrecoverable, inside a format whose central promise is deterministic revision history. A revision pinned the prose exactly and then pointed at whatever happened to be in the assets directory at read time, so the same `rev_id` could render differently on two machines.

Retention is the default because losing data silently is worse than using disk. Content-addressed storage makes the common case inexpensive — a blob recurring across many revisions is stored once, and carrying an unchanged asset forward costs nothing — but that is a secondary benefit, not the justification. A document format that quietly discards the previous version of a figure has failed at the thing it exists to do, and the remedy for a store that grows too large is an explicit, opt-in `verso gc --assets`, not silent overwriting.

### Why the asset list is in the revision ID preimage

A revision ID names a complete document state. Were the asset list recorded alongside the revision but excluded from the preimage, two revisions with identical prose and different images would share an ID, and replacing a diagram without touching the text would produce no new revision at all. Including the list also makes asset-only commits well-defined: `content-hash` unchanged, `asset:` lines differing, ID differing.

A revision with no assets contributes no `asset:` lines, so its preimage is byte-identical to format version 1.0 and every revision ID predating this change is stable. The `size` field is redundant with `hash` for identity and is included only so the preimage remains exactly the storage-format prefix, as it is for every other field.

## Constraints

- Assets MUST reside under the configured assets directory. Subdirectories are permitted (e.g., `assets/figures/fig1.png`).
- Implementations MUST NOT allow paths containing `..` segments or absolute paths, on commit, in a sync payload, in a bundle, or on an HTTP request. At commit time a reference MUST additionally resolve inside one of the configured `assets_dirs`; afterward the recorded asset list is the allowlist and no directory test is needed.
- Asset hashing operates on bytes. File I/O belongs in the CLI, not in `verso-core`, which is kept free of filesystem access so it continues to compile for `wasm32-unknown-unknown` (CI checks this).
- There is no maximum individual asset size defined here, but implementations MAY impose limits and SHOULD document them. A hosted server accepting unbounded binary payloads needs a quota.
- Asset metadata is part of the revision object. Asset binary content is stored separately, content-addressed by hash, and is NOT included in `.verso.<stem>/objects/`.
