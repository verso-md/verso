# Canonical Verso Markdown

Verso should enforce one canonical Markdown format at commit and save time, while keeping Spec §3 content hashing strictly lexical. One shared formatter in `verso-core` removes syntax churn across local editors, AI agents, Google Docs imports, and web saves without breaking historical revision IDs.

## Why change now

Markdown entering Verso from different tools arrives in conflicting styles. Google Docs exports carry stray backslash escapes (`2026\.`, `\+`, `wall\_e`) and trailing spaces on list items, AI agents vary list markers and table padding, and 80-column hard-wrapped prose triggers cascading multi-line conflicts during 3-way merges.

This formatting drift also complicates the planned [rich web editor](../rich-editor/rich-editor.md). When committed Verso documents already follow one canonical Markdown form, both browser editing and CLI authoring read and write the exact same syntax.

## Keep authoring formatting separate from §3 hashing

Canonical Markdown formatting runs at write boundaries (`verso new`, `verso commit`, `verso fmt`, local `serve.rs` saves, and saves on a hosted server) before Spec §3 canonicalization and SHA-256 hashing. Spec §3 in `crates/verso-core/src/canon.rs` remains frozen at its eight lexical rules.

This split avoids coupling revision identity to a Markdown parser. Any third-party verifier still needs only the eight string rules in Spec §3 to validate revision IDs, and future formatter bug fixes or GFM additions never invalidate historical `rev_id` values.

```
Author / Agent / Web Editor
  -> verso_core::format::format_markdown()   (canonical AST Markdown, written back to <stem>.md)
  -> verso_core::canon::canonicalize()       (Spec §3 lexical rules)
  -> SHA-256 content_hash -> rev_id
```

## Phase 1: Formatter in verso-core

Add `crates/verso-core/src/format.rs` using `pulldown-cmark` 0.13, which is already a dependency of `verso-core`. Parse with `into_offset_iter()` and `ENABLE_TABLES | ENABLE_STRIKETHROUGH | ENABLE_TASKLISTS | ENABLE_FOOTNOTES | ENABLE_YAML_STYLE_METADATA_BLOCKS`.

### Canonical rules

| Construct | Canonical form | Notes |
|---|---|---|
| YAML frontmatter | `---\n<verbatim>\n---` at byte 0 | Preserve body and key order verbatim for Marp and custom metadata. |
| Headings | ATX `#` through `######` | Convert setext headings to ATX, use one space after `#`, and drop closing `#` characters. |
| Paragraphs | Unwrapped, one line per paragraph | Collapse soft line breaks to a single space so concurrent sentence edits hit word-level `SubLine` merge in `merge.rs`. |
| Hard line breaks | Two trailing spaces followed by LF | Matches Spec §3 in `canon.rs`; represents intentional breaks only. |
| Unordered lists | `- item`, two-space indent per level | Normalize `*` and `+` to `-`. Keep tight lists tight and multi-paragraph items loose with one blank line. |
| Ordered lists | Sequential `1. `, `2. `, `3. ` | Convert `1)` to `1.`. Preserve explicit non-1 start numbers. |
| Task lists | `- [ ] item` and `- [x] item` | Lowercase `x`. |
| Blockquotes | `> text` with bare `>` on blank lines | Preserves GFM callouts such as `> [!NOTE]` and nested quotes. |
| Thematic breaks | `---` | Normalize `***`, `___`, and spaced variants to `---`, matching Marp slide dividers. |
| Code blocks | Backtick fences with verbatim body | Convert `~~~` and 4-space indented code blocks to backticks of length `max(3, longest_backtick_run + 1)`. Leave code, Mermaid, and 80-column snippets untouched. |
| GFM tables | Compact edged pipes: `\| A \| B \|` and `\| --- \| ---: \|` | Unpadded so editing one cell changes one line in diffs and 3-way merges. |
| Inline marks | `**bold**`, `*italic*`, `~~strike~~`, `` `code` `` | Normalize `__` to `**` and `_` to `*`. Use the shortest safe backtick run for code spans, adding padding spaces when the body starts or ends with a backtick. |
| Links and images | `[text](url "title")`, `[text][label]`, and `![alt](path)` | Preserve local asset paths verbatim for Spec §23 asset tracking. Preserve reference-style links as authored and group referenced `[label]: url` definitions at EOF alongside footnotes. |
| Footnotes | `[^id]` inline, `[^id]: body` grouped at EOF | Preserve author footnote identifiers in order of first reference. |
| Raw HTML | Verbatim passthrough | Copy block and inline HTML from source byte ranges without escaping or stripping. |
| Block spacing | One blank line between sibling blocks, one trailing LF | Strip leading blank lines and run `canon::canonicalize()` as the final pass. |

### Minimal escaping

For inline text runs, emit a minimally escaped candidate first, then parse it back with `pulldown-cmark` to verify it produces the exact same inline events. If the parse differs, fall back to stricter escaping for that run. This technique, borrowed from Tiny Little Office's `tlo.ts`, strips unnecessary Google Docs escapes (`2026\.`, `\+`, `wall\_e`) while keeping intentional literals such as `\*literal\*`.

### Phase 1 verification

1. Property tests with `proptest` asserting `format_markdown(&format_markdown(&s)) == format_markdown(&s)` on generated Markdown inputs.
2. Render-equivalence checks verifying that `pulldown-cmark` HTML output is unchanged before and after `format_markdown()` across every file in `examples/`, `spec/`, and `README.md`.
3. Asset-reference invariance asserting `scan_asset_references(&format_markdown(&s)) == scan_asset_references(&s)`.
4. Golden fixture check on a document exported from Google Docs, confirming clean normalization of Google Docs escapes, loose lists, and trailing breaks.

## Phase 2: Enforcement across CLI and servers

Ship an explicit `verso fmt` command first so the formatter can be tested on existing documents, then wire it into all commit and save paths.

1. **`verso fmt [path] [--check]` in `crates/verso-cli/src/cli.rs`:** Format the working copy in place, or exit non-zero under `--check` when formatting changes are needed.
2. **`verso new <file.md>` (`cli.rs`):** Format the initial document, write canonical bytes back to `<stem>.md` when modified (printing a one-line notice), and record revision 0.
3. **`verso commit` (`cli.rs`):** Format the working copy, write the formatted result back to `<stem>.md` so local editors match `HEAD`, and commit if the formatted content differs from `HEAD`.
4. **`verso status` and `verso diff` (`cli.rs`):** Compare `format_markdown(working_copy)` against `HEAD` for semantic dirtiness. When raw bytes differ from formatted bytes but formatted bytes match `HEAD`, report that only formatting differs rather than showing a false content diff.
5. **Web saves (`crates/verso-cli/src/serve.rs`, `crates/verso-core/src/save.rs`, and hosted servers):** Format incoming `req.content` before committing or running `merge_save`. Return the canonical content in the save response so `SourceEditor.svelte` and `App.svelte` reconcile `savedContent` without extra client plumbing.
6. **Suggestion acceptance (`serve.rs`, `cli.rs`, and hosted servers):** Format the post-patch document before committing accepted suggestions.
7. **Spec update (`spec/verso-spec.md`):** Document Canonical Verso Markdown as the authoring normalization layer and state explicitly that Spec §3 remains the normative content-hash canonicalization.

### Phase 2 verification

Add CLI integration tests in `crates/verso-cli/tests/` covering `verso fmt --check`, `verso new` normalization, `verso commit` working-copy write-back, `verso status` on unformatted changes, and `verso merge` converging two differently styled branches. Add server save tests verifying canonical `savedContent` responses and stale-save merges.

## Alternatives considered

- **Opt-in formatting in Git hooks instead of built-in enforcement:** Avoids rewriting files for users who keep custom Markdown styles in existing Git repos, at the cost of inconsistent formatting across CLI, agents, and browser edits and extra complexity in `RichEditor.svelte` to preserve untouched non-canonical syntax.
- **Preserve soft line breaks instead of unwrapping paragraphs:** Matches Prettier's `--prose-wrap preserve` default and keeps hand-wrapped 80-column prose intact, but leaves invisible soft breaks inside a WYSIWYG editor and weakens Verso's word-level `SubLine` merge when authors reflow wrapped paragraphs.
- **Put AST formatting inside Spec §3 content hashing:** Forces every conformant implementation to replicate an exact CommonMark and GFM printer and turns any formatter fix into a revision-ID breaking change.

## Settled decisions

1. **Reference-style links:** Preserve reference-style links (`[text][label]`) as authored for now and group referenced `[label]: url` definitions at EOF, similar to footnotes. Revisit later if strict single-form links prove simpler for the rich editor.
2. **Hard line breaks:** Use two trailing spaces (`  \n`), matching Spec §3 and standard Markdown conventions.
3. **Rollout staging:** Land Phase 1 and `verso fmt` in an initial PR to dogfood on real documents before enabling automatic commit and save enforcement in Phase 2, followed by the rich web editor.
