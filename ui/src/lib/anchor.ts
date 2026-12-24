/**
 * Text-anchor deep link utilities.
 * Parses/generates #anchor=...&prefix=...&suffix=... URL fragments
 * and locates matching text in the DOM.
 */

// NOTE: this duplicates crates/verso-core/src/anchor.rs. Both are pinned to the
// shared fixture spec/fixtures/anchors.json; change the spec (§13.2) and the
// fixture first, then align whichever side disagrees. Once verso-core is
// available to the browser as WASM, this should delegate to it.

import { unified } from 'unified';
import remarkParse from 'remark-parse';
import remarkGfm from 'remark-gfm';
import { toString as mdastToString } from 'mdast-util-to-string';
import type { Anchor } from './types';
import { canonicalize, canonicalSpan } from './canon';
import { scrollBehavior } from './scroll';

export interface TextAnchor {
  exact: string;
  prefix?: string;
  suffix?: string;
}

const markdownPlainTextProcessor = unified().use(remarkParse).use(remarkGfm);

/** Spec §13.2: up to 64 Unicode scalar values (USVs) of context per side. */
const MAX_CONTEXT_USVS = 64;

/**
 * mdast node types whose position span is a CommonMark block boundary and
 * which directly contain the inline content a selection lands in. Container
 * blocks (blockquote, list, listItem) aren't tracked directly — the leaf
 * blocks nested inside them already carry tighter boundaries, which
 * transitively respects container boundaries too.
 */
const LEAF_BLOCK_TYPES = new Set(['paragraph', 'heading', 'code', 'html', 'table', 'thematicBreak']);

/**
 * Convert a pair of UTF-16 code-unit offsets into `content` to USV offsets in
 * a single pass over `content` directly, without allocating a `chars` array.
 */
function utf16OffsetsToUsv(content: string, start16: number, end16: number): [number, number] {
  let utf16Count = 0;
  let usvCount = 0;
  let start: number | undefined;
  let end: number | undefined;
  for (const ch of content) {
    if (start === undefined && utf16Count >= start16) start = usvCount;
    if (end === undefined && utf16Count >= end16) {
      end = usvCount;
      break;
    }
    utf16Count += ch.length;
    usvCount++;
  }
  return [start ?? usvCount, end ?? usvCount];
}

/**
 * Recursively collect `[start, end)` UTF-16 offset ranges of leaf block-level
 * mdast nodes. Stops recursing once a node matches a `LEAF_BLOCK_TYPES` entry:
 * those types (paragraph/heading/code/html-block/table/thematicBreak) are
 * always leaves in mdast, except `'html'`, which mdast also uses for *inline*
 * HTML fragments (e.g. a stray `<span>` inside a paragraph's phrasing
 * content) — without this stop, those inline nodes would be visited as their
 * own (much tighter) boundary instead of deferring to their containing block.
 */
function collectLeafBlockRanges(node: unknown, ranges: Array<[number, number]>): void {
  if (!node || typeof node !== 'object') return;
  const n = node as { type?: string; position?: { start?: { offset?: number }; end?: { offset?: number } }; children?: unknown[] };
  if (
    n.type &&
    LEAF_BLOCK_TYPES.has(n.type) &&
    n.position?.start?.offset != null &&
    n.position?.end?.offset != null
  ) {
    ranges.push([n.position.start.offset, n.position.end.offset]);
    return;
  }
  if (Array.isArray(n.children)) {
    for (const child of n.children) collectLeafBlockRanges(child, ranges);
  }
}

let lastBlockRanges: { content: string; ranges: Array<[number, number]> } | null = null;

/**
 * `[start, end)` USV ranges of `content`'s leaf blocks, in document order. The last
 * document's are kept: a batch of anchors into one document parses it once.
 */
function leafBlockRangesUsv(content: string): Array<[number, number]> {
  if (lastBlockRanges?.content === content) return lastBlockRanges.ranges;
  const ranges16: Array<[number, number]> = [];
  collectLeafBlockRanges(markdownPlainTextProcessor.parse(content), ranges16);
  // Offsets are converted in one pass over the document, in ascending order.
  const bounds = ranges16.map(([start, rawEnd]): [number, number] => {
    // remark can include a paragraph's trailing blank-line newline in its
    // position; trim it so the boundary lands on the block's own text.
    let end = rawEnd;
    while (end > start && content[end - 1] === '\n') end--;
    return [start, end];
  });
  const usv = new Map<number, number>();
  let utf16 = 0;
  let count = 0;
  for (const offset of [...new Set(bounds.flat())].sort((a, b) => a - b)) {
    while (utf16 < offset && utf16 < content.length) {
      utf16 += content.codePointAt(utf16)! > 0xffff ? 2 : 1;
      count++;
    }
    usv.set(offset, count);
  }
  const ranges = bounds.map(([start, end]): [number, number] => [usv.get(start)!, usv.get(end)!]);
  lastBlockRanges = { content, ranges };
  return ranges;
}

/**
 * Compute the nearest block-boundary clamp for prefix/suffix capture around
 * the USV range `[start, end)`, per spec §13.2. Returns `[prefixFloor,
 * suffixCeiling]`: the prefix must not start before `prefixFloor`, and the
 * suffix must not end past `suffixCeiling`.
 */
function computeBlockBounds(
  content: string,
  chars: string[],
  start: number,
  end: number,
): [number, number] {
  let prefixFloor = 0;
  let suffixCeiling = chars.length;

  let ranges: Array<[number, number]>;
  try {
    ranges = leafBlockRangesUsv(content);
  } catch {
    return [prefixFloor, suffixCeiling];
  }

  for (const [blockStart, blockEnd] of ranges) {
    if (blockStart <= start && start <= blockEnd) {
      prefixFloor = Math.max(prefixFloor, blockStart);
    }
    if (blockStart <= end && end <= blockEnd) {
      suffixCeiling = Math.min(suffixCeiling, blockEnd);
    }
  }

  return [prefixFloor, suffixCeiling];
}

/**
 * Build an anchor from Unicode scalar value (USV) offsets into `content`,
 * per spec §13.1/§13.2. `start`/`end` are 0-indexed USV offsets (`end`
 * exclusive); `prefix`/`suffix` capture up to 64 USVs of context, clamped at
 * the nearest CommonMark block boundary.
 */
export function buildAnchorUsv(content: string, rev: string, start: number, end: number): Anchor {
  return anchorInChars(content, Array.from(content), rev, start, end);
}

/** `buildAnchorUsv`, given `content`'s characters. */
function anchorInChars(content: string, chars: string[], rev: string, start: number, end: number): Anchor {
  const clampedEnd = Math.min(end, chars.length);
  const clampedStart = Math.min(start, clampedEnd);
  const exact = chars.slice(clampedStart, clampedEnd).join('');

  const [prefixFloor, suffixCeiling] = computeBlockBounds(content, chars, clampedStart, clampedEnd);

  const prefixStart = Math.max(prefixFloor, clampedStart - MAX_CONTEXT_USVS);
  const prefix = chars.slice(prefixStart, clampedStart).join('');

  const suffixEnd = Math.min(suffixCeiling, clampedEnd + MAX_CONTEXT_USVS);
  const suffix = chars.slice(clampedEnd, suffixEnd).join('');

  return { rev, start: clampedStart, end: clampedEnd, exact, prefix, suffix };
}

/**
 * Build an anchor from UTF-16 code-unit offsets (e.g. `Range` offsets or
 * unist `position.offset` values, both of which are JavaScript string
 * indices) into `content`, converting to USV offsets internally so callers
 * never have to reason about the distinction.
 */
export function buildAnchorFromUtf16(
  content: string,
  rev: string,
  start16: number,
  end16: number,
): Anchor {
  const [start, end] = utf16OffsetsToUsv(content, start16, end16);
  return buildAnchorUsv(content, rev, start, end);
}

/**
 * `anchor`, made on the uncommitted text `shown`, as an anchor on revision `rev` that
 * was committed from it. `content` is that revision's text. A commit can change line
 * endings, for example, and so the offsets. Null if `content` is other text.
 */
export function anchorAfterCommit(anchor: Anchor, shown: string, content: string, rev: string): Anchor | null {
  if (content !== shown && content !== canonicalize(shown)) return null;
  const chars = Array.from(shown);
  const start = chars.slice(0, anchor.start).join('').length;
  const end = start + chars.slice(anchor.start, anchor.end).join('').length;
  const span = canonicalSpan(shown, content, { start, end });
  return span && buildAnchorFromUtf16(content, rev, span.start, span.end);
}

/**
 * `buildAnchorFromUtf16` for each `[start16, end16)` range of `ranges`, going over
 * `content` once rather than once per anchor.
 */
export function buildAnchorsFromUtf16(content: string, rev: string, ranges: Array<[number, number]>): Anchor[] {
  const chars = Array.from(content);
  // UTF-16 offset to USV offset, in one pass in ascending order.
  const usv = new Map<number, number>();
  let utf16 = 0;
  let count = 0;
  for (const offset of [...new Set(ranges.flat())].sort((a, b) => a - b)) {
    while (utf16 < offset && count < chars.length) utf16 += chars[count++].length;
    usv.set(offset, count);
  }
  return ranges.map(([start, end]) => anchorInChars(content, chars, rev, usv.get(start)!, usv.get(end)!));
}

/** Image alt text is excluded: `Selection.toString()` never includes `<img>` alt text,
 *  and neither does `markdown_plaintext_ws_map` in `crates/verso-core/src/reanchor.rs`. */
const PLAIN_TEXT_OPTIONS = { includeImageAlt: false } as const;

/**
 * Render a GFM table node to plain text with cells separated by spaces. `table` is a
 * `LEAF_BLOCK_TYPES` entry (it needs its own boundary, like any other leaf block), which
 * means a stop-at-first-leaf walk never reaches its `tableCell` children — so cell
 * separation has to be handled here explicitly rather than by adding `tableCell` to the
 * shared set (which a stop-at-first-leaf walk would never reach anyway).
 */
function renderTablePlainText(table: { children?: unknown[] }): string {
  const rows = (table.children ?? []) as Array<{ children?: unknown[] }>;
  return rows
    .map(row => ((row.children ?? []) as unknown[]).map(cell => mdastToString(cell, PLAIN_TEXT_OPTIONS)).join(' '))
    .join(' ');
}

/**
 * Recursively render an mdast node to plain text, emitting a single `' '` separator
 * after each leaf block (`LEAF_BLOCK_TYPES`) instead of concatenating all text with zero
 * separation. This mirrors how DOM text is normalized (`buildTextIndex` inserts a space
 * at every block boundary), so the two normalizations of the same content agree.
 *
 * Container blocks (blockquote, list, listItem) aren't block-level here — they're
 * walked into without adding a separator of their own, since the leaf blocks nested
 * inside them already contribute theirs. Tight list items already contain a `paragraph`
 * node, so no special case is needed for them.
 */
function renderBlockAwarePlainText(node: unknown): string {
  if (!node || typeof node !== 'object') return '';
  const n = node as { type?: string; children?: unknown[] };
  if (n.type && LEAF_BLOCK_TYPES.has(n.type)) {
    if (n.type === 'table') return renderTablePlainText(n) + ' ';
    return mdastToString(n, PLAIN_TEXT_OPTIONS) + ' ';
  }
  if (Array.isArray(n.children)) {
    return n.children.map(renderBlockAwarePlainText).join('');
  }
  return '';
}

/**
 * Render a raw Markdown fragment down to the plain text a Markdown processor emits for
 * it (stripping emphasis/strong/code/link/image syntax). Anchors sliced directly from
 * source (e.g. `verso suggest create --line`) store that raw syntax in `exact`, but the
 * DOM only ever contains the rendered plain text — this closes the gap when a literal
 * match against `exact` fails.
 *
 * Block-aware: inserts a space between blocks (paragraphs, list items, headings, ...) to
 * match how DOM text is normalized (see `buildTextIndex`), rather than concatenating
 * block content with zero characters between them.
 */
export function markdownToPlainText(source: string): string {
  try {
    const tree = markdownPlainTextProcessor.parse(source);
    // Every leaf block emits a trailing separator (see renderBlockAwarePlainText); trim
    // the one left over from the last block rather than special-casing it there.
    return renderBlockAwarePlainText(tree).trim();
  } catch {
    return source;
  }
}

/**
 * A `markdownToPlainText` that renders with the document's link reference
 * `definitions` (see `referenceDefinitionsSource`) appended. An anchor widened over
 * `[the spec][ref]` stores it without the `[ref]: ...` definition, which lives elsewhere
 * in the document; rendered alone, it keeps its literal brackets and never matches the
 * DOM. Only the document's real definitions are used, so undefined bracketed text
 * (`[optional]`) keeps its brackets, as it does in the rendered document.
 */
export function plainTextWithDefinitions(definitions: string): (source: string) => string {
  if (!definitions) return markdownToPlainText;
  // Prepended, not appended: a fragment can end inside an unclosed fenced code block
  // (a selection ending partway through one), which would swallow trailing definitions
  // as code text. Definitions render to nothing, and the blank line keeps them from
  // joining the fragment's first block.
  return source => markdownToPlainText(`${definitions}\n\n${source}`);
}

let definitionsCache: { content: string; definitions: string } | null = null;

/**
 * A standalone definition (`[label]: #`) for every link reference definition in `content`,
 * one per line. Pass it to `findExactOffsetInMarkdown` when searching a slice of the
 * document, and to `findTextInDom`/`findTextBySourcePosition` when resolving an anchor,
 * so reference links resolve against definitions outside the text being rendered.
 */
export function referenceDefinitionsSource(content: string): string {
  // Highlight passes call this once per anchor with the same document content.
  if (definitionsCache?.content === content) return definitionsCache.definitions;
  const definitions = collectReferenceDefinitions(content);
  definitionsCache = { content, definitions };
  return definitions;
}

function collectReferenceDefinitions(content: string): string {
  let tree: unknown;
  try {
    tree = markdownPlainTextProcessor.parse(content);
  } catch {
    return '';
  }
  const out: string[] = [];
  const walk = (node: unknown): void => {
    if (!node || typeof node !== 'object') return;
    const n = node as { type?: string; label?: unknown; children?: unknown[] };
    if (n.type === 'definition' && typeof n.label === 'string') {
      // Rebuild a standalone definition from the parsed label rather than slicing the
      // source: a definition inside a container (`> [ref]: /url` + `>   "title"`) would
      // otherwise carry its continuation's `>` marker, and appended outside the
      // blockquote the title would render as visible text. Only the label affects how
      // a reference link renders as plain text, so the URL is a placeholder and the
      // title is dropped. Line endings in a label are collapsed so it stays on one line;
      // only ASCII whitespace, as CommonMark label matching does, so an NBSP survives.
      out.push(`[${n.label.replace(/[ \t\r\n]+/g, ' ')}]: #`);
      return;
    }
    if (Array.isArray(n.children)) n.children.forEach(walk);
  };
  walk(tree);
  return out.join('\n');
}

/** [outputOffset, sourceOffset] pairs, both UTF-16 code-unit offsets, sorted by outputOffset. */
type WsMap = Array<[number, number]>;

/** A leaf source span plus the text it contributes to the plain-text output. */
interface PlainTextRun {
  text: string;
  start: number;
  end: number;
  block: unknown;
  /** True for an `html` node's value: strip `<...>` tag markup character-by-character
   *  rather than treating it as visible text (see the loop in `markdownPlaintextWsMap`). */
  stripTags?: boolean;
  /** For a fenced `code` node: its full source span, fences included. */
  fence?: { start: number; end: number };
}

/** Full source span of a fenced `code` or `heading` node, whose closing fence / setext
 *  underline isn't part of any run's text. */
// (An indented `code` node has no fences: its span equals its content, so it never extends.)
function fenceOf(node: unknown): { fence: { start: number; end: number } } | null {
  const n = node as { type?: string; position?: { start?: { offset?: number }; end?: { offset?: number } } };
  const start = n?.position?.start?.offset;
  const end = n?.position?.end?.offset;
  if ((n?.type !== 'code' && n?.type !== 'heading') || start == null || end == null) return null;
  return { fence: { start, end } };
}

/** Collect, in document order, the same leaf values `markdownToPlainText` renders
 *  (text/html/inlineCode/code values; no image alt text), each tagged with its
 *  source position and enclosing leaf block so the concatenated text can be mapped
 *  back to `source` and block transitions detected. `source` is the original Markdown
 *  string, used to locate a run's actual text within its node's source span — that
 *  span isn't always a literal bound on the value (see the `code`/`inlineCode` handling
 *  below). Table cells (`tableCell`) are each their own block, mirroring how
 *  `buildTextIndex` treats `td`/`th` as distinct blocks below, even though they aren't
 *  in `LEAF_BLOCK_TYPES` (that set is also used for prefix/suffix clamping, where
 *  per-cell granularity isn't wanted). */
function collectPlainTextRuns(
  node: unknown,
  source: string,
  runs: PlainTextRun[],
  currentBlock: unknown,
  imageStarts: number[],
): void {
  if (!node || typeof node !== 'object') return;
  const n = node as {
    type?: string;
    value?: unknown;
    children?: unknown[];
    position?: { start?: { offset?: number }; end?: { offset?: number } };
  };
  const start = n.position?.start?.offset;
  const end = n.position?.end?.offset;

  if (n.type === 'html') {
    if (start == null || end == null || typeof n.value !== 'string') return;
    // `html` covers both block-level HTML — e.g. `<div>inside</div>`, whose *visible*
    // text still needs to reach the plain-text output, since DocumentView renders
    // allowed HTML as real elements with real text content, not literal markup — and
    // inline HTML fragments split out of a paragraph's phrasing content (e.g. a stray
    // `<span>`/`</span>`, which alone carries no visible text). Distinguish by whether
    // we're already inside a leaf block: an inline fragment defers to its enclosing
    // paragraph/heading/cell; a block-level `html` node is its own block. Either way,
    // strip tag markup at the character level rather than dropping the run outright.
    const block = currentBlock ?? node;
    runs.push({ text: n.value, start, end, block, stripTags: true });
    return;
  }

  const block = n.type === 'tableCell' || (n.type && LEAF_BLOCK_TYPES.has(n.type)) ? node : currentBlock;

  if (typeof n.value === 'string') {
    if (start != null && end != null) {
      // An `inlineCode`/fenced `code` node's position span includes its delimiters
      // (backticks, or the fence + info-string line), so `start` is not the source
      // position of `text[0]` — every interior offset in the run would otherwise be
      // shifted by the delimiter length. Locate the value's actual substring within its
      // span so both interior offsets and a match ending partway through the run land
      // correctly; fall back to the untrimmed span if the value isn't found there
      // verbatim (e.g. an entity-decoded or backslash-escaped plain-text node).
      const raw = source.slice(start, end);
      const localIdx = raw.indexOf(n.value);
      const adjStart = localIdx >= 0 ? start + localIdx : start;
      // A `text` node's raw span can be longer than its decoded value (`&amp;amp;` decodes to
      // `&amp;`, which also occurs *inside* the raw span), so keep its full end: trimming to
      // the value's length would stop a match inside the entity.
      const adjEnd = localIdx >= 0 && n.type !== 'text' ? adjStart + n.value.length : end;
      runs.push({
        text: n.value,
        start: adjStart,
        end: adjEnd,
        block,
        ...(fenceOf(n.type === 'code' ? n : block) ?? {}),
      });
    }
    return;
  }
  // An image contributes nothing: a DOM selection spanning an <img> never includes its
  // alt text (alt text isn't a DOM text node), and `markdown_plaintext_ws_map` in
  // reanchor.rs omits it too. Its source start is still recorded (in document order), so
  // a match ending right before it can stop there instead of at the next visible
  // character (see `findExactOffsetInMarkdown`).
  if (n.type === 'image' || n.type === 'imageReference') {
    if (start != null) imageStarts.push(start);
    return;
  }
  if (Array.isArray(n.children)) {
    for (const child of n.children) collectPlainTextRuns(child, source, runs, block, imageStarts);
  }
}

/** A fenced code block or heading: full span plus where its content ends (before the
 *  closing fence / setext underline). */
interface FenceSpan {
  start: number;
  end: number;
  contentEnd: number;
}

/**
 * Render `source` Markdown down to the same whitespace-normalized plain text a Markdown
 * renderer would display, tracking an offset map from the normalized output back to
 * `source`. Mirrors `markdown_plaintext_ws_map` in `crates/verso-core/src/reanchor.rs`
 * (step 2c of reanchoring), so a multi-block DOM selection — whose rendered text has no
 * `- ` list markers or backticks — can be matched against raw Markdown source in a
 * single pass instead of falling back to a block-widened source span.
 */
function markdownPlaintextWsMap(
  source: string,
  tree: unknown,
): { plain: string; map: WsMap; imageStarts: number[]; fences: FenceSpan[] } {
  const runs: PlainTextRun[] = [];
  const imageStarts: number[] = [];
  collectPlainTextRuns(tree, source, runs, null, imageStarts);

  let plain = '';
  const map: WsMap = [];
  let prevWasSpace = false;
  let lastBlock: unknown = undefined;
  let lastRunEnd = 0;
  let sawRun = false;
  for (const run of runs) {
    if (sawRun && run.block !== lastBlock && !prevWasSpace) {
      // Matches Selection.toString()'s behavior of inserting a break between block-level
      // elements (see buildTextIndex's near-identical transition check above — keep the two
      // in sync) — mdast leaf values are otherwise concatenated with zero characters between
      // blocks, which real DOM text never is. Map this
      // synthetic character back to the end of the *preceding* run, not the start of
      // this one — a match ending exactly here is asking "where did the selected content
      // stop", not "where does the next block begin".
      map.push([plain.length, lastRunEnd]);
      plain += ' ';
      prevWasSpace = true;
    }
    lastBlock = run.block;
    sawRun = true;

    const rangeLen = run.end - run.start;
    let charOffset = 0;
    let inTag = false;
    for (const ch of run.text) {
      const srcOff = charOffset < rangeLen ? run.start + charOffset : run.end;
      charOffset += ch.length;
      if (run.stripTags) {
        if (ch === '<') {
          inTag = true;
          continue;
        }
        if (ch === '>') {
          inTag = false;
          continue;
        }
        if (inTag) continue;
      }
      if (/\s/.test(ch)) {
        if (!prevWasSpace) {
          map.push([plain.length, srcOff]);
          plain += ' ';
          prevWasSpace = true;
        }
      } else {
        map.push([plain.length, srcOff]);
        plain += ch;
        prevWasSpace = false;
      }
    }
    lastRunEnd = run.end;
  }
  // Like the block-break entries above, the end sentinel maps to the end of the last run,
  // not `source.length`, which would take in the source's trailing newline(s).
  map.push([plain.length, sawRun ? lastRunEnd : source.length]);
  // One span per node; its content ends at its *last* run.
  const byStart = new Map<number, FenceSpan>();
  for (const run of runs) {
    if (run.fence) byStart.set(run.fence.start, { ...run.fence, contentEnd: run.end });
  }
  const fences = [...byStart.values()];
  return { plain, map, imageStarts, fences };
}

/**
 * Map an offset into a `markdownPlaintextWsMap` output back to the original source.
 * `markdownPlaintextWsMap` pushes exactly one entry per output *character*, but an
 * astral character (e.g. an emoji) occupies two UTF-16 code units while still
 * contributing only one entry — so entry keys are not a dense `0..plain.length`
 * range once one appears, and this must search by the recorded key rather than
 * index into `map` directly.
 */
function mapWsOffset(map: WsMap, outPos: number): number {
  let lo = 0;
  let hi = map.length - 1;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    if (map[mid][0] === outPos) return map[mid][1];
    if (map[mid][0] < outPos) lo = mid + 1;
    else hi = mid - 1;
  }
  return map[Math.min(lo, map.length - 1)][1];
}

/**
 * Locate `text` (rendered plain text, e.g. from `Selection.toString()`) within
 * `source` Markdown by matching against a whitespace-normalized plain-text rendering
 * of `source`, then mapping the hit back to UTF-16 offsets in `source`. Returns `null`
 * if there is no match, or more than one (ambiguous). Used by `buildAnchor`
 * (`CommentTooltip.svelte`) for multi-block selections, where a literal search
 * against raw Markdown source can never match.
 */
export function findExactOffsetInMarkdown(
  source: string,
  text: string,
  bounds?: { start: number; end: number },
): { start: number; end: number } | null {
  const normalizedText = normalizeWhitespace(text);
  if (!normalizedText) return null;
  let tree: unknown;
  try {
    tree = markdownPlainTextProcessor.parse(source);
  } catch {
    return null;
  }
  const { plain, map, imageStarts, fences } = markdownPlaintextWsMap(source, tree);
  const lastChar = Array.from(normalizedText).pop()!;
  const lastCharOffset = normalizedText.length - lastChar.length;
  // With `bounds`, only occurrences whose first and last characters map inside
  // [bounds.start, bounds.end) count; the rest of `source` is there as parse context
  // (an enclosing `**` that opens before the bounds, definitions later in the document).
  let first = -1;
  let matches = 0;
  for (let at = plain.indexOf(normalizedText); at >= 0; at = plain.indexOf(normalizedText, at + 1)) {
    if (bounds) {
      const startSrc = mapWsOffset(map, at);
      const lastSrc = mapWsOffset(map, at + lastCharOffset);
      if (startSrc < bounds.start || lastSrc >= bounds.end) continue;
    }
    if (++matches > 1) return null;
    first = at;
  }
  if (first < 0) return null;
  const lastCharSrc = mapWsOffset(map, first + lastCharOffset);
  // The exclusive end maps to the source position of the next rendered character, or to
  // `source.length` after the last one. With `bounds`, either can fall past the selection's
  // element: a selection ending the last paragraph would otherwise take in the reference
  // definitions after it. Clamp before widening; widening still reaches a construct's
  // closing delimiter when the selection ends inside it.
  let end = mapWsOffset(map, first + normalizedText.length);
  // An image renders no text, so the next rendered character can sit after one the
  // selection never reached (`text![d](d.png) after` selected up to `text`). Stop at
  // the first image starting between the last selected character and that end.
  const lastCharEnd = lastCharSrc + lastChar.length;
  const image = imageStarts.find(s => s >= lastCharEnd);
  if (image != null && image < end) end = image;
  if (bounds) end = Math.min(end, Math.max(bounds.end, lastCharSrc + lastChar.length));
  // A selection that starts at or before a fenced block's opening fence (or a setext heading's
  // first line) and ends at its content's end must take in the closing fence / underline too,
  // or removing the span leaves a stray fragment. (The sentinel used to reach it only by
  // running to `source.length`.) Don't extend past `bounds`, or over an image the selection
  // never reached.
  // Widen first: a heading opening with inline markup (`**Bold** Title`) starts at its
  // delimiter, which only the widened start reaches.
  const widened = widenToInlineBoundaries(source, tree, mapWsOffset(map, first), end, lastCharSrc);
  for (const f of fences) {
    if (widened.start > f.start || widened.end <= f.start || widened.end < f.contentEnd || widened.end >= f.end) continue;
    if (bounds && f.end > bounds.end) continue;
    if (imageStarts.some(s => s >= widened.end && s < f.end)) continue;
    return { start: widened.start, end: f.end };
  }
  return widened;
}

/** Inline mdast nodes whose source span carries delimiters around rendered content. */
const DELIMITED_INLINE_TYPES = new Set(['inlineCode', 'emphasis', 'strong', 'delete', 'link', 'linkReference']);

interface DelimitedSpan {
  /** Full source span, delimiters included. */
  start: number;
  end: number;
  /** Source span of the rendered content, delimiters excluded. */
  contentStart: number;
  contentEnd: number;
}

function collectDelimitedSpans(node: unknown, source: string, spans: DelimitedSpan[]): void {
  if (!node || typeof node !== 'object') return;
  const n = node as {
    type?: string;
    value?: unknown;
    children?: Array<{ position?: { start?: { offset?: number }; end?: { offset?: number } } }>;
    position?: { start?: { offset?: number }; end?: { offset?: number } };
  };
  const start = n.position?.start?.offset;
  const end = n.position?.end?.offset;
  if (n.type && DELIMITED_INLINE_TYPES.has(n.type) && start != null && end != null) {
    let contentStart = start;
    let contentEnd = end;
    if (n.type === 'inlineCode' && typeof n.value === 'string') {
      // Same value-within-span lookup collectPlainTextRuns uses for inline code.
      const localIdx = source.slice(start, end).indexOf(n.value);
      if (localIdx >= 0) {
        contentStart = start + localIdx;
        contentEnd = contentStart + n.value.length;
      }
    } else if (n.children?.length) {
      const first = n.children[0].position?.start?.offset;
      const last = n.children[n.children.length - 1].position?.end?.offset;
      if (first != null && last != null) {
        contentStart = first;
        contentEnd = last;
      }
    }
    // A GFM bare-URL autolink (`https://example.com`) is a `link` whose text spans the
    // whole node: there are no delimiters to protect, so widening would only pull in
    // unselected URL text.
    if (contentStart > start || contentEnd < end) spans.push({ start, end, contentStart, contentEnd });
  }
  if (Array.isArray(n.children)) {
    for (const child of n.children) collectDelimitedSpans(child, source, spans);
  }
}

/**
 * Widen a `[start, end)` source range (UTF-16 offsets) so neither endpoint falls between
 * an inline construct's delimiters unless the whole range sits inside that construct's
 * content. A selection starting inside the code span `` `.verso` `` otherwise maps to a
 * slice that keeps the closing backtick but not the opening one: that slice renders with
 * a literal backtick, so it never matches the rendered DOM text. Widening to the whole
 * construct (`` `.verso` ... ``) keeps `exact` a slice that renders cleanly. When the
 * selection starts or ends partway through the construct's text, the widened anchor
 * covers the whole construct, since no narrower source slice renders as the selection.
 */
function widenToInlineBoundaries(
  source: string,
  tree: unknown,
  start: number,
  end: number,
  lastCharSrc: number,
): { start: number; end: number } {
  const spans: DelimitedSpan[] = [];
  collectDelimitedSpans(tree, source, spans);
  // `end` is the source position of the character *after* the selection, which can sit
  // past delimiters the selection never crossed. Step back over them (never before the
  // selection's last character) so the check below sees where the selection really ended:
  //  - past a closing delimiter: `c d` in `**a *b c* d**` ends inside the strong's
  //    content, not after its closing `**`;
  //  - past an opening delimiter: a selection `x (` ending right before a code span
  //    ends before it, not inside it.
  let retreated = true;
  while (retreated) {
    retreated = false;
    for (const span of spans) {
      if (span.end === end && span.contentEnd < end && span.contentEnd > lastCharSrc) {
        end = span.contentEnd;
        retreated = true;
      } else if (span.start < end && end <= span.contentStart && lastCharSrc < span.start) {
        end = span.start;
        retreated = true;
      }
    }
  }
  let changed = true;
  while (changed) {
    changed = false;
    for (const span of spans) {
      const inContent = span.contentStart <= start && end <= span.contentEnd;
      if (inContent) continue;
      if (span.start < start && start < span.end) {
        start = span.start;
        changed = true;
      }
      if (span.start < end && end < span.end) {
        end = span.end;
        changed = true;
      }
    }
  }
  return { start, end };
}

/**
 * Return the raw and (if different) rendered plain-text forms of a prefix/suffix
 * snippet, for disambiguation matches that should tolerate either form.
 */
function markdownVariants(text: string | undefined, render: (s: string) => string = markdownToPlainText): string[] {
  if (!text) return [];
  const raw = collapseWhitespace(text.replace(/^\n+|\n+$/g, ''));
  if (!raw) return [];
  const rendered = collapseWhitespace(render(raw).replace(/^\n+|\n+$/g, ''));
  return rendered && rendered !== raw ? [raw, rendered] : [raw];
}

/**
 * Render prefix/exact/suffix together (rather than field-by-field) and split the result
 * back around `resolvedExact`. Markdown delimiters can straddle the prefix/exact or
 * exact/suffix boundary — e.g. a raw source anchor where prefix ends in "**" and suffix
 * begins with the matching "**" — so rendering each field in isolation leaves the
 * delimiter unresolved (a lone "**" has no Markdown meaning by itself). Rendering the
 * concatenation resolves the delimiter pair correctly.
 */
function jointContextVariants(
  prefix: string | undefined,
  exactRaw: string,
  suffix: string | undefined,
  resolvedExact: string,
  render: (s: string) => string = markdownToPlainText,
): { prefix: string | null; suffix: string | null } {
  if (!prefix && !suffix) return { prefix: null, suffix: null };
  const combined = `${prefix ?? ''}${exactRaw}${suffix ?? ''}`;
  const rendered = collapseWhitespace(render(combined));
  const idx = rendered.indexOf(resolvedExact);
  if (idx === -1) return { prefix: null, suffix: null };
  // resolvedExact can recur elsewhere in `rendered` (e.g. a phrase repeated across
  // adjacent lines, which is exactly the prefix/exact/suffix shape the CLI produces).
  // Rather than trust the first indexOf match, which could slice the wrong prefix/suffix
  // pair, pick whichever occurrence lands closest to where the raw prefix would end once
  // rendered on its own — the same distance heuristic findTextBySourcePosition already
  // relies on for its approxOffset fallback.
  const approxPrefixLen = prefix ? collapseWhitespace(render(prefix)).length : 0;
  let bestIdx = idx;
  let bestDist = Math.abs(idx - approxPrefixLen);
  for (
    let next = rendered.indexOf(resolvedExact, idx + resolvedExact.length);
    next !== -1;
    next = rendered.indexOf(resolvedExact, next + resolvedExact.length)
  ) {
    const dist = Math.abs(next - approxPrefixLen);
    if (dist < bestDist) {
      bestDist = dist;
      bestIdx = next;
    }
  }
  return {
    prefix: rendered.slice(0, bestIdx).replace(/^\n+|\n+$/g, ''),
    suffix: rendered.slice(bestIdx + resolvedExact.length).replace(/^\n+|\n+$/g, ''),
  };
}

/** Collapse a run of whitespace to a single space, without trimming the ends —
 *  used where the result's length must stay aligned with adjacent text for
 *  position-based matching (unlike normalizeWhitespace, which trims). */
function collapseWhitespace(s: string): string {
  return s.replace(/\s+/g, ' ');
}

/** Parse a #comment=<id> URL hash, returning the comment ID or null. */
export function parseCommentFragment(hash: string): string | null {
  if (!hash || !hash.startsWith('#')) return null;
  const params = new URLSearchParams(hash.slice(1));
  return params.get('comment');
}

/** Parse a #suggestion=<id> URL hash, returning the suggestion ID or null. */
export function parseSuggestionFragment(hash: string): string | null {
  if (!hash || !hash.startsWith('#')) return null;
  return new URLSearchParams(hash.slice(1)).get('suggestion');
}

/** Parse a URL hash into a TextAnchor, or null if it's not an anchor fragment. */
export function parseAnchorFragment(hash: string): TextAnchor | null {
  if (!hash || !hash.startsWith('#')) return null;
  const params = new URLSearchParams(hash.slice(1));
  const exact = params.get('anchor');
  if (!exact) return null;
  return {
    exact,
    prefix: params.get('prefix') || undefined,
    suffix: params.get('suffix') || undefined,
  };
}

/**
 * Build an anchor URL fragment from selected text and surrounding context.
 * selectionOffset is the character offset of the selection within fullText,
 * used to derive prefix/suffix from the correct occurrence.
 */
export function buildAnchorFragment(
  exact: string,
  fullText: string,
  selectionOffset: number,
): string {
  const params = new URLSearchParams();
  params.set('anchor', exact);

  // Check if exact text appears multiple times — add prefix/suffix for disambiguation.
  // Compare against normalized text so this agrees with findTextInDom's own
  // whitespace-collapsed matching (an anchor unique in raw text can still be
  // ambiguous once whitespace/line-wraps are collapsed).
  const normalizedFullText = normalizeWhitespace(fullText);
  const normalizedExact = normalizeWhitespace(exact);
  const firstIdx = normalizedExact ? normalizedFullText.indexOf(normalizedExact) : -1;
  const secondIdx = firstIdx !== -1 ? normalizedFullText.indexOf(normalizedExact, firstIdx + 1) : -1;
  if (secondIdx !== -1 && firstIdx !== -1) {
    const prefixText = fullText.slice(Math.max(0, selectionOffset - 50), selectionOffset);
    const suffixText = fullText.slice(selectionOffset + exact.length, selectionOffset + exact.length + 50);
    if (prefixText) params.set('prefix', prefixText);
    if (suffixText) params.set('suffix', suffixText);
  }

  return '#' + params.toString();
}

/** Pre-computed text node index for a DOM subtree. Reuse across multiple searches. */
export interface TextIndex {
  textNodes: { node: Text; start: number }[];
  fullText: string;
  /** Whitespace-collapsed view of fullText, with a synthetic space inserted at
   *  block-element boundaries (mirroring how Selection.toString() renders them). */
  normalizedText: string;
  /** normalizedMap[i] is the offset in fullText corresponding to normalizedText[i]. */
  normalizedMap: number[];
}

const BLOCK_SELECTOR =
  'p, li, h1, h2, h3, h4, h5, h6, blockquote, td, th, tr, pre, dd, dt, ' +
  'div, section, article, figure, table, thead, tbody, details, summary, dl';

function closestBlockAncestor(el: Element | null): Element | null {
  return el?.closest(BLOCK_SELECTOR) ?? null;
}

/** Collapse a run of whitespace to a single space, and trim the ends. Used to
 *  normalize search strings (`exact`/`prefix`/`suffix`) the same way DOM text is
 *  normalized, so anchors spanning a hard line-wrap or a block boundary still match. */
export function normalizeWhitespace(s: string): string {
  return s.replace(/\s+/g, ' ').trim();
}

/** Build a reusable text node index from a DOM subtree. */
export function buildTextIndex(root: Element): TextIndex {
  const filter: NodeFilter = {
    acceptNode(node) {
      if ((node.parentElement as HTMLElement | null)?.closest('.heading-anchor')) {
        return NodeFilter.FILTER_SKIP;
      }
      return NodeFilter.FILTER_ACCEPT;
    },
  };
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, filter);
  let accumulated = '';
  const normalizedChars: string[] = [];
  const normalizedMap: number[] = [];
  const textNodes: { node: Text; start: number }[] = [];
  let lastBlock: Element | null = null;
  let lastWasSpace = false;
  let tn: Text | null;
  while ((tn = walker.nextNode() as Text | null)) {
    const block = closestBlockAncestor(tn.parentElement);
    if (lastBlock !== null && block !== lastBlock && normalizedChars.length && !lastWasSpace) {
      // Insert a separator at the block boundary, matching Selection.toString()'s
      // behavior of inserting a line break between block-level elements — DOM text
      // nodes are otherwise concatenated with zero characters between blocks.
      normalizedChars.push(' ');
      normalizedMap.push(accumulated.length);
      lastWasSpace = true;
    }
    lastBlock = block;

    const text = tn.textContent || '';
    textNodes.push({ node: tn, start: accumulated.length });
    for (let i = 0; i < text.length; i++) {
      const ch = text[i];
      if (/\s/.test(ch)) {
        if (!lastWasSpace) {
          normalizedChars.push(' ');
          normalizedMap.push(accumulated.length + i);
          lastWasSpace = true;
        }
      } else {
        normalizedChars.push(ch);
        normalizedMap.push(accumulated.length + i);
        lastWasSpace = false;
      }
    }
    accumulated += text;
  }
  return { textNodes, fullText: accumulated, normalizedText: normalizedChars.join(''), normalizedMap };
}

/** Map a [start, end) range in a TextIndex's normalizedText back to raw fullText offsets. */
function toRawRange(index: TextIndex, normStart: number, normEnd: number): [number, number] {
  const rawStart = index.normalizedMap[normStart];
  const rawEnd = normEnd < index.normalizedMap.length ? index.normalizedMap[normEnd] : index.fullText.length;
  return [rawStart, rawEnd];
}

/**
 * Check whether the text surrounding a candidate match at `[idx, idx + len)` agrees with
 * whichever of `prefix`/`suffix` the anchor actually carries. A side with no stored
 * context (undefined) is treated as satisfied — there's nothing to validate against, and
 * plenty of legitimate anchors carry no context at all.
 */
function contextMatchesAt(
  accumulated: string,
  idx: number,
  len: number,
  prefix: string | undefined,
  prefixVariants: string[],
  suffix: string | undefined,
  suffixVariants: string[],
): boolean {
  if (prefix && !prefixVariants.some(pv => idx - pv.length >= 0 && accumulated.startsWith(pv, idx - pv.length))) {
    return false;
  }
  if (suffix && !suffixVariants.some(sv => accumulated.startsWith(sv, idx + len))) {
    return false;
  }
  return true;
}

/**
 * Search `textIndex` for a single candidate string and resolve it to a Range, using
 * prefix/suffix for disambiguation when it occurs more than once. `isFallback` marks a
 * candidate that isn't the literal `exact` text (i.e. a rendered-plain-text substitution)
 * — a unique match for such a candidate is only accepted if it agrees with whatever
 * prefix/suffix context the anchor carries, since the fallback can otherwise turn an
 * unrelated passage that happens to render to the same words into a false unique match
 * (e.g. once the anchor's original blocks have been edited away). A literal match doesn't
 * have this risk: it's the same text that was actually selected, so it's accepted as-is.
 */
function matchCandidate(
  textIndex: TextIndex,
  searchExact: string,
  prefix: string | undefined,
  suffix: string | undefined,
  exactRaw: string,
  isFallback: boolean,
  render: (s: string) => string = markdownToPlainText,
): Range | null {
  const { textNodes, normalizedText: accumulated } = textIndex;

  const firstMatch = accumulated.indexOf(searchExact);
  if (firstMatch === -1) return null;

  // prefix/suffix are independently raw-source slices, so they may still contain Markdown
  // syntax even when `exact` itself matched literally (or vice versa). Try both the raw and
  // rendered form of each when disambiguating below, plus the jointly-rendered form (which
  // resolves delimiters that straddle the prefix/exact or exact/suffix boundary).
  const jointContext = jointContextVariants(prefix, exactRaw.replace(/^\n+|\n+$/g, ''), suffix, searchExact, render);
  const prefixVariants = markdownVariants(prefix, render);
  if (jointContext.prefix !== null) prefixVariants.push(jointContext.prefix);
  const suffixVariants = markdownVariants(suffix, render);
  if (jointContext.suffix !== null) suffixVariants.push(jointContext.suffix);

  const secondMatch = accumulated.indexOf(searchExact, firstMatch + searchExact.length);
  if (secondMatch === -1) {
    if (
      isFallback &&
      !contextMatchesAt(accumulated, firstMatch, searchExact.length, prefix, prefixVariants, suffix, suffixVariants)
    ) {
      return null;
    }
    return buildRange(textNodes, ...toRawRange(textIndex, firstMatch, firstMatch + searchExact.length));
  }

  // Multiple occurrences — collect all remaining matches, then use prefix/suffix to pick the right one.
  const allMatches: number[] = [firstMatch, secondMatch];
  let searchFrom = secondMatch + searchExact.length;
  while (true) {
    const idx = accumulated.indexOf(searchExact, searchFrom);
    if (idx === -1) break;
    allMatches.push(idx);
    searchFrom = idx + searchExact.length;
  }

  // Narrow candidates by prefix: verify the text immediately preceding each
  // candidate matches the prefix snippet (rather than using a global indexOf,
  // which would anchor incorrectly when the prefix itself appears multiple times).
  let candidates = allMatches;
  if (prefixVariants.length > 0) {
    const prefixCandidates = allMatches.filter(idx =>
      prefixVariants.some(pv => {
        const start = idx - pv.length;
        return start >= 0 && accumulated.startsWith(pv, start);
      }),
    );
    if (prefixCandidates.length > 0) candidates = prefixCandidates;
  }

  // Pick the first candidate whose suffix matches, if suffix provided.
  if (suffixVariants.length > 0) {
    for (const idx of candidates) {
      if (suffixVariants.some(sv => accumulated.startsWith(sv, idx + searchExact.length))) {
        return buildRange(textNodes, ...toRawRange(textIndex, idx, idx + searchExact.length));
      }
    }
    // No occurrence matched the suffix — return null rather than the wrong occurrence.
    return null;
  }

  // No suffix — return the first (prefix-narrowed) candidate.
  const idx = candidates[0];
  return buildRange(textNodes, ...toRawRange(textIndex, idx, idx + searchExact.length));
}

/** Find text in a DOM subtree, returning a Range. Uses prefix/suffix for disambiguation.
 *  Accepts an optional pre-built TextIndex to avoid repeated TreeWalker traversals. */
export function findTextInDom(
  root: Element,
  exact: string,
  prefix?: string,
  suffix?: string,
  index?: TextIndex,
  definitions = '',
): Range | null {
  // Normalize whitespace (collapsing runs, incl. newlines, to a single space) so that
  // anchors whose selected span crosses a hard line-wrap or a block boundary still match —
  // `exact` is captured from Selection.toString(), which renders those as spaces/newlines,
  // while buildTextIndex's normalizedText applies the same collapsing to DOM text.
  const searchExact = normalizeWhitespace(exact);
  if (!searchExact) return null;

  const textIndex = index ?? buildTextIndex(root);

  // Render `exact` and its prefix/suffix with the document's reference definitions, so
  // `[text][ref]` reads as `text` both in candidates and in context checks.
  const render = plainTextWithDefinitions(definitions);
  const literalResult = matchCandidate(textIndex, searchExact, prefix, suffix, exact, false, render);
  if (literalResult) return literalResult;

  // Anchors sliced from raw Markdown source (rather than captured from a DOM selection)
  // can contain syntax (*emph*, `code`, **bold**, links) that's absent from rendered
  // DOM text, or span multiple blocks (where the raw source has zero separation but the
  // DOM's normalizedText has a space at the boundary — see markdownToPlainText). If the
  // literal exact text isn't found, try its rendered plain-text form in two ways:
  //   - the rendered plain-text of the raw `exact` (handles both syntax-stripping and
  //     cross-block separation correctly)
  //   - the rendered plain-text of the whitespace-collapsed `exact` (legacy — collapsing
  //     first can mangle a block boundary into literal bullet/heading markers, so it
  //     resolves a different, narrower set of anchors than the raw form)
  // Each is resolved independently (including its own context validation above), so a
  // candidate that merely *occurs* somewhere never silently overrides one that's actually
  // supported by context. When both resolve — to different locations, with no context to
  // decide between them — prefer the legacy candidate: it's the one anchors have resolved
  // against historically, so this stays additive rather than introducing a new regression
  // surface for anchors the raw candidate can now also (wrongly) match.
  const renderedRaw = normalizeWhitespace(render(exact));
  const rawResult = renderedRaw ? matchCandidate(textIndex, renderedRaw, prefix, suffix, exact, true, render) : null;

  const renderedCollapsed = normalizeWhitespace(render(searchExact));
  const collapsedResult =
    renderedCollapsed && renderedCollapsed !== renderedRaw
      ? matchCandidate(textIndex, renderedCollapsed, prefix, suffix, exact, true, render)
      : null;

  return collapsedResult ?? rawResult;
}

/** Where `range`, which begins and ends in text of `index`, is in its `fullText`. */
export function offsetsInText(index: TextIndex, range: Range): { start: number; end: number } | null {
  const offset = (container: Node, at: number) => {
    const found = index.textNodes.find(({ node }) => node === container);
    return found && found.start + at;
  };
  const start = offset(range.startContainer, range.startOffset);
  const end = offset(range.endContainer, range.endOffset);
  return start === undefined || end === undefined ? null : { start, end };
}

/** The range of `[start, end)` in the `fullText` of `index`: the reverse of `offsetsInText`. */
export function rangeInText(index: TextIndex, start: number, end: number): Range | null {
  return buildRange(index.textNodes, start, end);
}

function buildRange(
  textNodes: { node: Text; start: number }[],
  rangeStart: number,
  rangeEnd: number,
): Range | null {
  const range = document.createRange();
  let startSet = false;

  for (const { node, start } of textNodes) {
    const nodeEnd = start + (node.textContent?.length || 0);
    if (!startSet && nodeEnd > rangeStart) {
      range.setStart(node, rangeStart - start);
      startSet = true;
    }
    if (startSet && nodeEnd >= rangeEnd) {
      range.setEnd(node, rangeEnd - start);
      break;
    }
  }

  return startSet ? range : null;
}

/** Parsed source-position bounds for a single DOM element. */
export interface SourceElementBounds {
  el: Element;
  start: number;
  end: number;
}

/**
 * Build a reusable list of source-position bounds from a DOM subtree.
 * Skips elements whose attributes are missing or non-numeric.
 * Pass the result to `findTextBySourcePosition` to avoid rescanning the DOM on every
 * anchor lookup within a single highlight pass.
 */
export function buildSourceElementIndex(root: Element): SourceElementBounds[] {
  const result: SourceElementBounds[] = [];
  for (const el of root.querySelectorAll<HTMLElement>('[data-source-start][data-source-end]')) {
    const start = Number(el.dataset.sourceStart);
    const end = Number(el.dataset.sourceEnd);
    if (Number.isFinite(start) && Number.isFinite(end)) {
      result.push({ el, start, end });
    }
  }
  return result;
}

/**
 * Find text in a DOM subtree using source position attributes to scope the search
 * to the correct block element before doing text matching.
 *
 * Finds the element with the tightest [data-source-start]/[data-source-end] bounds
 * that bracket [anchorStart, anchorEnd], then searches for `exact` within just that
 * element. This sidesteps prefix/suffix disambiguation entirely, which is what breaks
 * when stored anchor context contains Markdown syntax (e.g. `# ` heading markers)
 * that is absent from rendered DOM text.
 *
 * `exact` is ideally DOM-renderable text (not raw Markdown), which is what an anchor's
 * `exact` field contains when captured from a DOM selection. When `exact` is instead a
 * raw-source slice (e.g. a CLI-created suggestion/comment) and contains Markdown syntax,
 * this falls back to matching its rendered plain-text equivalent.
 *
 * When multiple occurrences of `exact` exist within the scoped element, picks the one
 * whose rendered-text offset is closest to (anchorStart - elementSourceStart). Pass
 * `source`, the text the offsets are for, to count whitespace there as it is rendered.
 *
 * Pass a precomputed `sourceIndex` (from `buildSourceElementIndex`) to avoid
 * rescanning the DOM on every call within a highlight pass.
 *
 * When no single element brackets the range (a cross-block anchor), uses the elements
 * holding the anchor's first and last characters to pick among occurrences in `root`.
 *
 * Returns null if no element locates the range or if `exact` is absent there.
 */
export function findTextBySourcePosition(
  root: Element,
  exact: string,
  anchorStart: number,
  anchorEnd: number,
  sourceIndex?: SourceElementBounds[],
  definitions = '',
  source?: string,
): Range | null {
  if (!exact) return null;

  const elements = sourceIndex ?? buildSourceElementIndex(root);

  let bestEl: Element | null = null;
  let bestElStart = 0;
  let bestSpan = Infinity;

  for (const { el, start: elStart, end: elEnd } of elements) {
    if (elStart <= anchorStart && elEnd >= anchorEnd) {
      const span = elEnd - elStart;
      // Use <= so that when two elements share identical source bounds (e.g. a <p> and
      // an inner <span>), the later/deeper element in document order wins.
      if (span <= bestSpan) {
        bestSpan = span;
        bestEl = el;
        bestElStart = elStart;
      }
    }
  }

  if (!bestEl) return findCrossBlockBySourcePosition(root, exact, anchorStart, anchorEnd, elements, definitions);

  const idx = buildTextIndex(bestEl);
  if (!idx.fullText) return null;

  let workingExact = normalizeWhitespace(exact);
  if (!workingExact) return null;
  let occurrences = collectOccurrences(idx.normalizedText, workingExact);
  let usedRenderedFallback = false;

  // Raw-source `exact` may contain Markdown syntax stripped from the rendered DOM text
  // (see findTextInDom); fall back to the rendered plain-text equivalent within this block,
  // rendered with the document's reference definitions.
  if (occurrences.length === 0) {
    const rendered = normalizeWhitespace(plainTextWithDefinitions(definitions)(exact));
    if (rendered && rendered !== workingExact) {
      workingExact = rendered;
      occurrences = collectOccurrences(idx.normalizedText, workingExact);
      usedRenderedFallback = true;
    }
  }

  if (occurrences.length === 0) return null;
  if (occurrences.length === 1) {
    return buildRange(idx.textNodes, ...toRawRange(idx, occurrences[0], occurrences[0] + workingExact.length));
  }

  // The approxOffset heuristic below assumes `exact`'s raw-source length roughly tracks
  // its rendered length, which only holds when no Markdown was stripped. Once the rendered
  // fallback kicks in, Markdown syntax before the match can shift the raw offset far enough
  // to point at the wrong occurrence — safer to bail and let the caller's prefix/suffix-based
  // disambiguation (findTextInDom) pick the right one instead of guessing.
  if (usedRenderedFallback) return null;

  // Multiple occurrences: pick the one whose rendered offset is closest to the
  // anchor's source-relative position. This approximation is good enough for
  // typical Markdown content where syntax characters add only a few bytes of offset.
  const approxOffset = source === undefined
    ? anchorStart - bestElStart
    : source.slice(bestElStart, anchorStart).replace(/\s+/g, ' ').length;
  let best = occurrences[0];
  let bestDist = Math.abs(occurrences[0] - approxOffset);
  for (const pos of occurrences.slice(1)) {
    const dist = Math.abs(pos - approxOffset);
    if (dist < bestDist) { bestDist = dist; best = pos; }
  }
  return buildRange(idx.textNodes, ...toRawRange(idx, best, best + workingExact.length));
}

/** The innermost element whose source bounds satisfy `contains`. */
function innermostSourceElement(
  elements: SourceElementBounds[],
  contains: (start: number, end: number) => boolean,
): Element | null {
  let best: Element | null = null;
  let bestSpan = Infinity;
  for (const { el, start, end } of elements) {
    if (contains(start, end) && end - start <= bestSpan) {
      bestSpan = end - start;
      best = el;
    }
  }
  return best;
}

/**
 * Resolve an anchor that no single source-positioned element brackets (it spans
 * sibling blocks, e.g. two paragraphs). Searches all of `root`, then keeps only the
 * occurrence that starts inside the element holding `anchorStart` and ends inside
 * the element holding the anchor's last character. That tells repeated text apart
 * even when the anchor has no prefix/suffix to disambiguate with (e.g. `A\n\nB` in
 * `A\n\nB\n\nA\n\nB`). Returns null if either end has no source-positioned element
 * or no occurrence (literal or rendered plain text) lands inside both.
 */
function findCrossBlockBySourcePosition(
  root: Element,
  exact: string,
  anchorStart: number,
  anchorEnd: number,
  elements: SourceElementBounds[],
  definitions: string,
): Range | null {
  if (anchorEnd <= anchorStart) return null;
  const startEl = innermostSourceElement(elements, (s, e) => s <= anchorStart && anchorStart < e);
  const endEl = innermostSourceElement(elements, (s, e) => s < anchorEnd && anchorEnd <= e);
  if (!startEl || !endEl) return null;

  const idx = buildTextIndex(root);
  const literal = normalizeWhitespace(exact);
  const rendered = normalizeWhitespace(plainTextWithDefinitions(definitions)(exact));
  for (const needle of new Set([literal, rendered])) {
    if (!needle) continue;
    for (const pos of collectOccurrences(idx.normalizedText, needle)) {
      const range = buildRange(idx.textNodes, ...toRawRange(idx, pos, pos + needle.length));
      if (range && startEl.contains(range.startContainer) && endEl.contains(range.endContainer)) {
        return range;
      }
    }
  }
  return null;
}

/** Collect all indices at which `needle` occurs in `haystack`. */
function collectOccurrences(haystack: string, needle: string): number[] {
  const occurrences: number[] = [];
  let searchFrom = 0;
  while (true) {
    const pos = haystack.indexOf(needle, searchFrom);
    if (pos === -1) break;
    occurrences.push(pos);
    searchFrom = pos + needle.length;
  }
  return occurrences;
}

/** Inline elements a highlight may wrap whole when the range covers all of their text. */
const LIFTABLE_INLINE = new Set([
  'A', 'ABBR', 'B', 'CODE', 'DEL', 'EM', 'I', 'INS', 'KBD', 'MARK', 'S', 'SMALL',
  'SPAN', 'STRONG', 'SUB', 'SUP', 'U',
]);

const isBlankText = (n: Node | null): n is Text =>
  !!n && n.nodeType === Node.TEXT_NODE && (n as Text).data.trim() === '';

/**
 * Wrap a Range in as few `mark` elements as possible.
 *
 * `surroundContents` throws `InvalidStateError` whenever the range partially
 * selects a non-Text node — which happens whenever the anchor starts or ends
 * inside an inline element (`code`, `strong`, `em`, a link), or crosses a
 * CommonMark block boundary. So the range is first reduced to the text nodes it
 * touches, splitting the two boundary nodes so every node is covered in full.
 * Segments are collected before any mutation, since splitting would otherwise
 * invalidate the walker mid-iteration.
 *
 * Each covered text node is then lifted to its outermost inline ancestor whose
 * text the range covers entirely, so a fully selected `<code>` is wrapped as a
 * whole rather than from inside its padding. Adjacent sibling units are grouped
 * into one mark, bridging whitespace-only text between them, so a span such as
 * "content-addressed `.verso` store" renders as a single continuous mark.
 *
 * Whitespace-only text is never wrapped on its own: rehype-stringify emits
 * `<ul>\n<li>`, so the inter-item `"\n"` is a direct child of `<ul>` — wrapping it
 * would place a `<mark>` there, which is not a valid `<ul>` child. It only joins
 * a mark when it sits between two other units under the same parent, which means
 * that parent holds inline content.
 */
export function wrapRange(range: Range, makeMark: () => HTMLElement): HTMLElement[] {
  const root = range.commonAncestorContainer;
  const walker = document.createTreeWalker(
    root.nodeType === Node.ELEMENT_NODE ? root : root.parentNode!,
    NodeFilter.SHOW_TEXT,
  );
  const segments: Array<[Text, number, number]> = [];
  let n: Node | null;
  while ((n = walker.nextNode())) {
    const t = n as Text;
    if (!range.intersectsNode(t)) continue;
    const s = t === range.startContainer ? range.startOffset : 0;
    const e = t === range.endContainer ? range.endOffset : t.data.length;
    if (e > s) segments.push([t, s, e]);
  }

  // Split the boundary nodes so each segment is a whole text node. Only the
  // start and end containers can be partial, and when they are the same node
  // there is exactly one segment, so splitting never shifts a later segment.
  const covered: Text[] = [];
  const splitParents = new Set<Node>();
  for (const [t, s, e] of segments) {
    let node = t;
    if (e < node.data.length || s > 0) splitParents.add(node.parentNode!);
    if (e < node.data.length) node.splitText(e);
    if (s > 0) node = node.splitText(s);
    covered.push(node);
  }
  const coveredSet = new Set<Node>(covered);

  const coverage = new Map<Element, boolean>();
  const fullyCovered = (el: Element): boolean => {
    let result = coverage.get(el);
    if (result === undefined) {
      // Every text node must be covered, and so must every element that holds
      // no text (an <img>, <br>, <svg>): selecting only a link's caption must not
      // lift the link and pull an unselected image into the mark. The range is
      // live, so it still describes the selection after the boundary splits.
      result = true;
      const w = document.createTreeWalker(el, NodeFilter.SHOW_TEXT | NodeFilter.SHOW_ELEMENT);
      let node: Node | null;
      while ((node = w.nextNode())) {
        const ok = node.nodeType === Node.TEXT_NODE
          ? coveredSet.has(node)
          : !!node.textContent || range.intersectsNode(node);
        if (!ok) { result = false; break; }
      }
      coverage.set(el, result);
    }
    return result;
  };

  // Lift each covered text node to its outermost fully covered inline ancestor.
  // Never lift a code block's `<code>` out from under its `<pre>`: other code
  // (mermaid rendering, `pre > code` styles) relies on that parent-child link.
  const units: Node[] = [];
  for (const t of covered) {
    let unit: Node = t;
    let parent = unit.parentElement;
    while (
      parent &&
      LIFTABLE_INLINE.has(parent.tagName) &&
      parent.parentElement?.tagName !== 'PRE' &&
      fullyCovered(parent)
    ) {
      unit = parent;
      parent = parent.parentElement;
    }
    if (unit === t && isBlankText(t)) continue;
    if (units[units.length - 1] !== unit) units.push(unit);
  }

  // Group consecutive siblings (allowing whitespace-only text between them).
  const runs: Node[][] = [];
  for (const unit of units) {
    const run = runs[runs.length - 1];
    if (run) {
      const bridge: Node[] = [];
      let sib = run[run.length - 1].nextSibling;
      while (sib !== unit && isBlankText(sib) && coveredSet.has(sib)) {
        bridge.push(sib);
        sib = sib.nextSibling;
      }
      if (sib === unit) {
        run.push(...bridge, unit);
        continue;
      }
    }
    runs.push([unit]);
  }

  const marks: HTMLElement[] = [];
  try {
    for (const run of runs) {
      const mark = makeMark();
      run[0].parentNode!.insertBefore(mark, run[0]);
      for (const node of run) mark.appendChild(node);
      marks.push(mark);
    }
  } catch (e) {
    // Unwind any runs already wrapped before this one failed, and rejoin the
    // split boundary text, so a mid-wrap exception leaves the DOM as it was.
    for (const mark of marks) {
      const parent = mark.parentNode;
      if (parent) {
        while (mark.firstChild) parent.insertBefore(mark.firstChild, mark);
        parent.removeChild(mark);
        parent.normalize();
      }
    }
    for (const parent of splitParents) parent.normalize();
    throw e;
  }
  // A blank boundary piece that was split off but never wrapped would otherwise
  // leave its text fragmented. Rejoining is safe: every wrapped piece now sits
  // inside a mark element, so normalize() cannot merge it back out.
  for (const parent of splitParents) parent.normalize();
  return marks;
}

/**
 * Scroll a range into view and briefly highlight it. Returns the highlight
 * marks (empty if the range couldn't be wrapped).
 *
 * A mark given `data-keep` before the highlight fades is kept in the document
 * as an unstyled `mark.thread-anchor` instead of being removed, so something
 * (a popover) can stay anchored to it; whoever set `data-keep` removes it
 * with releaseKeptMarks().
 */
export function scrollToAndHighlight(range: Range): HTMLElement[] {
  let marks: HTMLElement[];
  try {
    marks = wrapRange(range, () => {
      const mark = document.createElement('mark');
      mark.className = 'anchor-hl';
      return mark;
    });
  } catch (e) {
    console.warn('scrollToAndHighlight: could not surround range', e);
    const startNode = range.startContainer.parentElement;
    if (startNode) startNode.scrollIntoView({ behavior: scrollBehavior(), block: 'center' });
    return [];
  }
  if (marks.length === 0) return marks;

  marks[0].scrollIntoView({ behavior: scrollBehavior(), block: 'center' });

  // Remove the highlights after animation completes
  setTimeout(() => {
    for (const mark of marks) {
      if (mark.dataset.keep !== undefined) mark.className = 'thread-anchor';
      else unwrapMark(mark);
    }
  }, 2500);
  return marks;
}

function unwrapMark(mark: HTMLElement): void {
  const parent = mark.parentNode;
  if (parent) {
    while (mark.firstChild) parent.insertBefore(mark.firstChild, mark);
    parent.removeChild(mark);
    parent.normalize();
  }
}

/**
 * Release marks kept with `data-keep` (see scrollToAndHighlight): ones still
 * flashing are removed when the flash ends, ones already faded now.
 */
export function releaseKeptMarks(marks: HTMLElement[]): void {
  for (const mark of marks) {
    delete mark.dataset.keep;
    if (mark.classList.contains('thread-anchor')) unwrapMark(mark);
  }
}
