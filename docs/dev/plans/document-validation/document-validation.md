# Feature: Document Validation

> **Implemented.** This is the plan as written before the work, kept for its reasoning. Where it differs from the code or `spec/`, those are right.

## Problem Statement

**Who**: Authors using verso to write and maintain Markdown documents — technical writers, developers, docs teams.

**Pain**: verso's `validate` command checks store integrity (hashes, revision graph, object consistency) but does nothing about the *content* of the document. Authors publish broken asset references, dead heading links, and missing images without any warning — and only discover the problem when a reader reports it or the document renders incorrectly.

**Impact**: Broken references erode trust in verso as a publishing tool. Authors expect a document system to catch "did I break anything?" before they push.

---

## Proposed Solution

Extend `verso validate` with a **content validation pass** that runs after the existing store-integrity checks. It reports broken asset references, unresolvable internal links, and missing assets — without touching the revision history or blocking normal authoring.

Content validation is **advisory by default**: warnings don't prevent `commit` or `push`. A `--strict` flag (or future CI integration) can make them errors.

---

## User Stories

- As an author, I want `verso validate` to tell me when an image I referenced doesn't exist in asset-blobs, so I don't publish a broken document.
- As an author, I want `verso validate` to flag internal links like `[see intro](#introduction)` that don't match any heading in the document, so I catch link rot before sharing.
- As a CI pipeline, I want `verso validate --strict` to exit non-zero when content errors are found, so broken documents don't ship.
- As an author, I want validation to run fast on large documents, so I don't skip it.

---

## Core Principles Check

✅ **Local-first**: All validation is purely local — no network calls, no server dependency.

✅ **One binary**: Extends the existing `verso validate` command; no new binaries or services.

✅ **Portable format**: Validation logic operates on the `.verso.<stem>/` store and the working copy `.md` — no hidden state.

✅ **Non-destructive**: Validation never modifies the working copy, store, or revision history.

---

## MVP Scope

### In scope

- [ ] **Asset reference validation**: cross-check `scan_asset_references()` output against blobs in `asset-blobs/` — report any referenced path with no corresponding blob
- [ ] **Internal heading link validation**: parse `[text](#anchor)` links; normalize the anchor (GitHub-flavored: lowercase, spaces→hyphens, strip punctuation); check against headings extracted from the working copy
- [ ] **Missing asset files on disk**: warn when a referenced asset blob exists in the store but the file is absent from the `assets/` directory (i.e., the blob was never checked out)
- [ ] **Exit codes**: exit 0 (clean), 1 (warnings), 2 (store errors) — consistent with existing validate behavior
- [ ] **`--strict` flag**: treat warnings as errors (exit 1 → exits as error)
- [ ] **Machine-readable output**: `--json` flag emits structured results for CI/tooling consumption

### Out of scope (for later)

- [ ] External link validation (HTTP reachability checks)
- [ ] Cross-document link validation (multi-file wikis)
- [ ] Front matter / YAML schema validation
- [ ] Linting rules (prose style, heading hierarchy, etc.)
- [ ] `verso commit --validate` (hook into commit)
- [ ] Unused asset detection (blobs in store with no markdown reference)

---

## Validation Rules (MVP)

### Rule V-01: Asset reference has a blob

```
WARNING: asset reference 'assets/diagram.png' has no blob in asset-blobs/
  referenced at: document.md (line 42)
```

**How**: `scan_asset_references()` already returns the set of referenced paths. Walk `asset-blobs/` and compare. Any reference without a corresponding entry is a V-01 warning.

**Severity**: Warning (not blocking). An author may reference an asset they plan to add before committing.

---

### Rule V-02: Internal heading anchor resolves

```
WARNING: internal link '#getting-strated' has no matching heading
  referenced at: document.md (line 87)
  did you mean: '#getting-started'?
```

**How**: Extract all `## Heading Text` headings from the working copy. Normalize each to a GitHub-flavored anchor (lowercase, spaces→hyphens, strip non-alphanumeric except hyphens). Parse all `[text](#anchor)` links. Report any `#anchor` with no matching heading. Offer a nearest-match suggestion using edit distance.

**Severity**: Warning. Authors use fragment links that resolve in their renderer but differ slightly from GFM normalization.

---

### Rule V-03: Blob exists but asset file missing from disk

```
WARNING: asset blob exists for 'assets/chart.svg' but file is not on disk
  hint: the blob is in asset-blobs/ — copy it to assets/ to restore
```

**How**: For each blob in `asset-blobs/`, check whether the corresponding file exists under the configured `assets_dir`. Missing file = V-03 warning.

**Severity**: Warning. This is a recoverable state; the content is safe in the store.

---

## Output Format

Default (human-readable):

```
verso validate document.md

Store integrity: OK (12 revisions, 3 asset blobs)

Content validation:
  WARNING [V-01] assets/diagram.png — no blob in asset-blobs/ (line 42)
  WARNING [V-02] #getting-strated — no matching heading (line 87, did you mean #getting-started?)

2 warnings. Run with --strict to treat warnings as errors.
```

With `--json`:

```json
{
  "store": { "ok": true, "revision_count": 12, "asset_blob_count": 3 },
  "content": [
    { "rule": "V-01", "severity": "warning", "path": "assets/diagram.png", "line": 42, "message": "no blob in asset-blobs/" },
    { "rule": "V-02", "severity": "warning", "anchor": "#getting-strated", "line": 87, "message": "no matching heading", "suggestion": "#getting-started" }
  ]
}
```

---

## Success Metrics

- Authors catch broken asset references *before* pushing (measured by: `verso validate` warnings resolved before `verso push` in CLI telemetry, if enabled)
- `verso validate --strict` adopted in at least one CI pipeline within 60 days of release
- Zero new false positives reported in first month (V-01 and V-02 fire only when genuinely broken)

---

## Open Questions

1. **Validation against HEAD or working copy?** V-01 and V-02 check the working copy. Should there be a mode to validate a specific committed revision? Useful for CI on push. Leaning: working copy for now, revision mode in v2.
2. **GFM anchor normalization**: GitHub's algorithm is the de-facto standard but not universal. Do we commit to GFM, or make the normalization pluggable? Leaning: GFM, document it.
3. **`verso commit` integration**: Should `--validate` be a flag on `verso commit` (warn-on-commit)? Deferred to after MVP — keeps the MVP footprint small and avoids changing commit behavior.
4. **Unused asset detection**: Blobs with no markdown reference aren't broken, but they inflate bundle size. Worth a future `--full` flag.

---

## Acceptance Criteria

**V-01 — Asset reference without blob**
Given a document with `![chart](assets/chart.png)` and no `chart.png` blob in `asset-blobs/`,
when I run `verso validate document.md`,
then the output contains a V-01 warning referencing the asset path and line number.

**V-02 — Unresolvable heading anchor**
Given a document with `[see intro](#introducton)` and a heading `## Introduction`,
when I run `verso validate document.md`,
then the output contains a V-02 warning with the broken anchor and a "did you mean #introduction?" suggestion.

**V-03 — Blob exists, file missing**
Given `asset-blobs/` contains a blob for `assets/logo.svg` but `assets/logo.svg` does not exist on disk,
when I run `verso validate document.md`,
then the output contains a V-03 warning.

**Clean document**
Given a document with all assets present and all internal links resolving,
when I run `verso validate document.md`,
then the output reports "0 warnings" and exits 0.

**Strict mode**
Given a document with at least one V-01 or V-02 warning,
when I run `verso validate --strict document.md`,
then the process exits with a non-zero exit code.

**JSON output**
Given any document,
when I run `verso validate --json document.md`,
then the output is valid JSON matching the schema above and exits 0 (warnings do not affect exit code unless `--strict`).

**Store errors still block**
Given a document with a corrupted object hash,
when I run `verso validate document.md`,
then the store error is reported and the process exits 2, regardless of `--strict`.
