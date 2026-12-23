# Rich web editor

Add a lightweight Svelte 5 WYSIWYG editing mode (`RichEditor.svelte`) modeled on Tiny Little Office's `<to-text>` architecture alongside `SourceEditor.svelte`. Non-technical reviewers can edit formatted prose directly in the browser without touching Markdown syntax, while developers keep raw source editing one click away.

## Why change now

Verso's web UI currently switches from rendered reading in `DocumentView.svelte` into raw CodeMirror Markdown in `SourceEditor.svelte`. That works well for developers, but reviewers opening a `vso.pub` or `verso serve` link to tighten a paragraph or fix a heading hit raw Markdown markup (`**bold**`, pipe tables, link syntax).

Because `ui/dist` is embedded directly in the Rust CLI and server binaries, pulling in a heavy rich-text framework such as ProseMirror or TipTap adds significant bundle size and another abstraction layer over Markdown. Tiny Little Office's MIT-licensed `<to-text>` demonstrates that a unidirectional `contenteditable` editor with mobile Safari fixes, IME support, undo folding, and smart clipboard fits in roughly 2,600 lines of zero-dependency TypeScript.

## Relationship to Canonical Verso Markdown

This editor pairs naturally with [Canonical Verso Markdown](../canonical-markdown/canonical-markdown.md), where paragraphs are unwrapped and formatting syntax is uniform. Even if shipped before canonical enforcement lands, storing the raw Markdown slice on non-prose card blocks (and optionally on untouched prose blocks) keeps diffs surgical and prevents data loss on complex documents.

## Architecture

### Core modules in `ui/src/lib/richEditor/`

- **`model.ts` and `ops.ts`:** Flat block model covering prose blocks (`h`, `p`, flat `li` with `depth`, `ord`, and `done`, and `quote`) plus atomic card blocks (`frontmatter`, `code`, `table`, `hr`, `image`, `html`, and `footnote_def`). Pure operations (`splice`, `move`, `text`) with `apply` (structural sharing) and `invert`. Keeping lists flat in the model and grouping runs of `li` into `<div role="list">` at render time keeps Enter, Backspace, Tab/Shift+Tab, and Alt+Up/Down simple.
- **`markdownCodec.ts`:** Parse Markdown with the existing `remark-parse`, `remark-gfm`, and `remark-frontmatter` packages into flat `Block[]`, and serialize back to Canonical Verso Markdown matching `verso-core/src/format.rs`. Any construct that does not flatten cleanly (multi-paragraph list items, nested blockquotes, raw HTML, GFM tables, fenced code or Mermaid blocks, YAML frontmatter) wraps as an atomic card carrying its raw Markdown slice so nothing is ever lost or mangled.
- **`textops.ts` and `history.ts`:** Pure edit and selection transforms adapted from `<to-text>` (`insertRuns`, `backspace`, `forwardDelete`, `splitAt`, `shiftItems`, `moveItems`, `toggleMark`, two-step Markdown shortcuts for `# `, `- `, `1. `, and `> ` so `Mod+Z` restores the typed marker, and 700 ms typing-burst undo folding).
- **`clipboard.ts`:** Copy puts clean plain prose without Markdown punctuation in `text/plain` (so pasting into Slack or email carries no stray `**` or backticks) and rich HTML plus raw Markdown metadata in `text/html`. Paste accepts Verso HTML, external rich HTML (such as Google Docs), and Markdown plain text.

### Svelte 5 component (`ui/src/components/RichEditor.svelte`)

- **Unidirectional `contenteditable="true"`:** Every `beforeinput` calls `e.preventDefault()`, computes `Op[]` and the next model selection, updates `blocks`, and lets Svelte 5 keyed `{#each}` reconcile only changed blocks. Zero `execCommand`, zero `innerHTML`, and only one DOM readback (`domToRuns()`) on `compositionend` for IME.
- **Safari and iOS hardening ported from `<to-text>`:**
  - Block key inheritance so typing mutates the existing `<p>` or `<li>` in place (preserving iOS autocorrect context and selection), assigning a fresh key only after IME composition to flush browser-inserted DOM nodes.
  - WebKit `requestAnimationFrame` selection flush paired with a `writing` guard so Safari does not drop selections or emit stale `selectionchange` events at offset 0.
  - Trailing `<br>` caret placement guard so the cursor stays visible in empty blocks on Safari.
  - iOS empty-line Backspace and Delete fallback in `keydown` where Safari omits `beforeinput`.
  - Scroll discipline tracking recent user actions against manual scrolling so redraws and autosaves never hijack viewport position.
- **Formatting UI:** Floating selection bubble for bold, italic, code, strikethrough, and link, plus standard shortcuts (`Mod+B/I/E/K`, `Tab`/`Shift+Tab`, `Alt+Up/Down`, `Mod+Enter` for tasks).
- **Non-prose cards:** Code and Mermaid fences, GFM tables, frontmatter, horizontal rules, images, and raw HTML render inside `contenteditable="false"` cards using Verso's existing preview styles, with `ownEvent()` letting interactive card controls keep their own events. In v1, clicking a card jumps straight to that block's offset in Source mode through `modeSwitchAnchor.ts` (inline card popovers can be added later).
- **Drop-in integration with Edit mode:** Keep Read/Review mode (`DocumentView.svelte`) separate from Edit mode so comment highlight `<span>` elements never collide with `contenteditable` reconciliation. Add a segmented Rich / Source toggle inside Edit mode in `App.svelte` and `TopBar.svelte`, defaulting to Rich and remembering the user's last choice in `localStorage`. Both `RichEditor.svelte` and `SourceEditor.svelte` bind to the exact same `editorContent`, `isDirty`, `editDraft.ts`, `verso:save-request`, `verso:saved`, and `verso:remote-content` events with zero backend changes, preserving scroll and cursor position across switches via `modeSwitchAnchor.ts`.

## Alternatives considered

- **Embed ProseMirror or TipTap:** Ships mature plugin ecosystems and rich table editing faster, at the cost of a much larger bundle embedded in the Rust binary, heavier Markdown serialization glue, and another large dependency tree.
- **Edit directly inside `DocumentView.svelte` with live comment highlights:** Removes the Read/Edit mode boundary, but interleaving `contenteditable` mutations with fuzzy-anchored comment `<span>` overlays creates severe DOM and selection bugs.
- **Mount Tiny Little Office's `<to-text>` Lit element directly:** Avoids porting `text.ts` to Svelte 5, but adds `lit` as a second UI framework alongside Svelte 5 and couples the editor to TLO's `.tlo` block model rather than Verso's CommonMark and GFM dialect.

## Verification

1. Unit tests in `vitest` for `markdownCodec` round-tripping against `verso-core/src/format.rs` fixtures, `textops`, `history`, and `clipboard` (including Google Docs HTML paste).
2. Playwright browser tests covering typing, Markdown shortcuts, undo/redo, IME composition, copy/paste, Rich and Source mode switching with scroll preservation, autosave and `verso:remote-content` sync, and mobile viewports.
3. Measure `ui/dist` gzipped bundle size before and after adding `RichEditor.svelte` (target ~15 to 20 KB gzipped, zero new npm dependencies).

## Settled decisions

1. **Default Edit mode:** Open Rich mode by default and remember the user's last Rich/Source choice in `localStorage`.
2. **Card editing interaction (v1):** Clicking a non-prose card jumps directly to that block's offset in Source mode via `modeSwitchAnchor.ts`. Inline card editors remain a future follow-up.
3. **Sequencing:** Land `canonical-markdown` Phase 1 (`verso fmt`) and Phase 2 (built-in enforcement) first so `RichEditor.svelte` targets Canonical Verso Markdown directly.
