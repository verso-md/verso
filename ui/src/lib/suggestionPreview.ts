// What accepting a suggestion will do: its current and suggested text rendered as
// prose, and the affected paragraph as it will read afterwards, with tracked-change
// marks (struck deletions, marked insertions) from the Compare view's prose diff.

import type { LinkBase } from './markdown';
import { unified } from 'unified';
import remarkParse from 'remark-parse';
import remarkFrontmatter from 'remark-frontmatter';
import remarkGfm from 'remark-gfm';
import type { Anchor } from './types';
import { normalizeWhitespace } from './anchor';
import { canonicalize, canonicalSpan, fileSpan } from './canon';
import { MEDIA, nestingTooDeep, renderPassage, renderPassageDiff } from './proseDiff';

export type SuggestionKind = 'replace' | 'delete' | 'insert';

export interface SuggestionPreview {
  kind: SuggestionKind;
  /** See `SuggestionChange.whole`. */
  whole: boolean;
  /** The removed text rendered as prose: the anchored text, or for a deletion or
   * insertion just the words it removes ('' for an insertion). */
  currentHtml: string;
  /** The added text rendered as prose: the replacement, or the inserted words ('' for a deletion). */
  suggestedHtml: string;
  /** The affected paragraph after accepting, with changes marked; null if the anchor can't be found. */
  resultHtml: string | null;
  /**
   * When there is no resulting paragraph, a partial insertion or deletion is shown
   * as the anchored text with its change marked, so the added or removed words keep
   * their place. Null otherwise.
   */
  changeHtml: string | null;
  /**
   * A replacement whose two sides render the same (a link destination, say): the
   * difference is only in the Markdown, so the sides should be shown as source.
   */
  sameRendering: boolean;
}

/** Paragraphs longer than this are not previewed in context (bounds the diff). */
export const RESULT_MAX_CHARS = 20_000;

export interface SuggestionChange {
  kind: SuggestionKind;
  /** Text the suggestion removes ('' for an insertion). */
  removed: string;
  /** Text the suggestion adds ('' for a deletion). */
  added: string;
  /** A deletion of the whole anchored passage, not just words at one end of it. */
  whole: boolean;
}

/**
 * What a suggestion does. Anchors are never empty, so an insertion arrives as the
 * anchored text with words added before or after it, and a deletion as the anchored
 * text with words dropped from one end. Only whole words at an end count: a change
 * inside the text (or inside a word, code span or link) is shown as a replacement,
 * since the added or removed piece wouldn't read on its own.
 */
export function classifySuggestion(exact: string, replacement: string): SuggestionChange {
  if (!exact.trim() && replacement.trim()) return { kind: 'insert', removed: '', added: replacement, whole: false };
  if (exact.trim() && !replacement.trim()) return { kind: 'delete', removed: exact, added: '', whole: true };
  const added = edgeRun(replacement, exact);
  if (added) return { kind: 'insert', removed: '', added, whole: false };
  const removed = edgeRun(exact, replacement);
  if (removed) return { kind: 'delete', removed, added: '', whole: false };
  return { kind: 'replace', removed: exact, added: replacement, whole: false };
}

/** The words `longer` adds at either end of `shorter`, when split at whitespace; else null. */
function edgeRun(longer: string, shorter: string): string | null {
  const core = shorter.trim();
  if (!core || longer.length <= shorter.length) return null;
  // The run is all at one end, so `core` is at the start or the end of `longer`: in
  // `cat` -> `concat cat` it is the second one.
  const text = longer.trim();
  const lead = longer.indexOf(text);
  for (const at of [lead, lead + text.length - core.length]) {
    if (!longer.startsWith(core, at)) continue;
    const before = longer.slice(0, at);
    const after = longer.slice(at + core.length);
    const run = before.trim() ? before : after;
    // The run must be separated from the kept text by whitespace.
    if (before.trim() ? !/\s$/.test(before) : !/^\s/.test(after)) continue;
    // Inline Markdown syntax may pair with text outside the run (`a **b` -> `**b`),
    // so such runs wouldn't render on their own.
    if (/[`*_~[\]<>\\]/.test(run)) return null;
    return run.trim() || null;
  }
  return null;
}

/** What locating an anchor needs. Without `start`, the first match is taken. */
type Locatable = Pick<Anchor, 'exact' | 'prefix' | 'suffix'> & { start?: number };

/**
 * The anchored span in `content`, as UTF-16 offsets. Mirrors the server's
 * `find_anchor_in_content`: of the occurrences of `exact` whose prefix and suffix
 * match, the one nearest `start` (the earlier one in a tie). Occurrences may overlap.
 */
export function locateAnchor(content: string, anchor: Locatable): { start: number; end: number } | null {
  const { exact, prefix, suffix } = anchor;
  // The server can't locate an empty anchor (and rejects creating one).
  if (!exact) return null;
  const fits = (at: number) =>
    (!prefix || (at >= prefix.length && content.startsWith(prefix, at - prefix.length)))
    && (!suffix || content.startsWith(suffix, at + exact.length));
  const span = (at: number) => ({ start: at, end: at + exact.length });
  const stored = usvToUtf16(content, anchor.start ?? 0);
  if (content.startsWith(exact, stored) && fits(stored)) return span(stored);
  const at = nearest(content, fitting(content, anchor), anchor.start ?? 0);
  return at === null ? null : span(at);
}

/** Every UTF-16 offset at which `exact` occurs in `content` between `prefix` and `suffix`. */
function* fitting(content: string, { exact, prefix, suffix }: Locatable): Generator<number> {
  for (const at of occurrences(content, prefix + exact + suffix)) yield at + prefix.length;
}

/**
 * The span of the canonical text of `content`, the file as it is, that accepting a
 * suggestion on `anchor` replaces. Its offsets are for the committed text, which is
 * canonical, or for the file. Null when they are for neither, or for two different
 * places, and the text occurs more than once: a preview of the wrong copy is worse
 * than none.
 *
 * If they are for neither and the text occurs once, that is the span, though the
 * server refuses it if the suggestion was made on an uncommitted copy that is gone.
 * Without the committed text, that looks the same as an edit above the anchor, which
 * the server follows.
 */
export function certainSpan(content: string, anchor: Locatable): { start: number; end: number } | null {
  if (!anchor.exact) return null;
  const canonical = canonicalText(content);
  const composed = {
    exact: composedText(anchor.exact),
    prefix: composedText(anchor.prefix),
    suffix: composedText(anchor.suffix),
  };
  const spanAt = (start: number) => ({ start, end: start + composed.exact.length });
  if (anchor.start === undefined) {
    const [first] = fitting(canonical, composed);
    return first === undefined ? null : spanAt(first);
  }
  const committed = spanAtOffset(canonical, anchor, anchor.start);
  const inFile = content === canonical ? null : spanAtOffset(content, anchor, anchor.start);
  if (inFile) {
    const mapped = canonicalSpan(content, canonical, inFile);
    if (!mapped || (committed && committed.start !== mapped.start)) return null;
    return mapped;
  }
  if (committed) return committed;
  const [only, another] = fitting(canonical, composed);
  return only !== undefined && another === undefined ? spanAt(only) : null;
}

interface Span { start: number; end: number }

/**
 * Where `anchor` is in `content`, the file as it is. `holds` says whether its text is
 * there, and `exact` is that text with the characters of the file: as in the source,
 * or as rendered if that is what the anchor has (`rendered` renders a part of the source).
 *
 * Its offsets are for the committed text or for the file (see certainSpan). When its
 * context is gone, or it has rendered text, they count if its text is there, best with
 * the context. Otherwise they are taken to be for the committed text.
 */
export function spanInFile(
  content: string,
  anchor: Anchor,
  rendered: (source: string) => string,
): Span & { exact: string; holds: boolean } {
  const canonical = canonicalText(content);
  const offsetsIn = (text: string) => ({ start: usvToUtf16(text, anchor.start), end: usvToUtf16(text, anchor.end) });
  const inCanonical = offsetsIn(canonical);
  const committed = fileSpan(content, canonical, inCanonical);
  const readings: { at: Span; canonicalAt: Span | null }[] = [{ at: committed, canonicalAt: inCanonical }];
  if (content !== canonical) {
    const at = offsetsIn(content);
    if (at.start !== committed.start || at.end !== committed.end) {
      readings.push({ at, canonicalAt: canonicalSpan(content, canonical, at) });
    }
  }
  const found = (at: Span, exact = content.slice(at.start, at.end)) => ({ exact, ...at, holds: true });

  const certain = certainSpan(content, anchor);
  const span = certain && fileSpan(content, canonical, certain);
  if (span && readings.some(r => r.at.start === span.start)) return found(span);

  const exact = canonicalize(anchor.exact);
  const holding: { at: Span; canonicalAt: Span | null; exact?: string }[] = [];
  for (const { at, canonicalAt } of readings) {
    if (at.start >= at.end) continue;
    const isLiteral = canonicalize(content.slice(at.start, at.end)) === exact;
    const asRendered = isLiteral ? undefined : renderedExact(content.slice(at.start, at.end), canonical, canonicalAt, anchor.exact, rendered);
    if (isLiteral || asRendered !== undefined) holding.push({ at, canonicalAt, exact: asRendered });
  }
  // Only when there is a choice: it takes parsing the document.
  const context = ({ canonicalAt }: { canonicalAt: Span | null }) => (canonicalAt ? contextKept(canonical, canonicalAt, anchor) : 0);
  let best = holding[0];
  if (holding.length > 1 && context(holding[1]) > context(best)) best = holding[1];
  // The only copy with the text and context of the anchor, unless rendered text with
  // that context is where the offsets are.
  if (span && !(best?.exact !== undefined && context(best) === 2)) return found(span);
  return best ? found(best.at, best.exact) : { exact: anchor.exact, ...committed, holds: false };
}

/** `exact` with the characters of `source`, a part of the file, if that renders to it. `at` is where it is in `canonical`. */
function renderedExact(
  source: string,
  canonical: string,
  at: Span | null,
  exact: string,
  rendered: (source: string) => string,
): string | undefined {
  const composed = exact.normalize('NFC');
  const plain = normalizeWhitespace(composed);
  const text = normalizeWhitespace(rendered(source));
  if (text.normalize('NFC') === plain) return text;
  // A part that begins or ends within a link or bold text doesn't render on its own.
  if (!at || normalizeWhitespace(renderedBetween(canonical, at.start, at.end) ?? '') !== plain) return undefined;
  return source.normalize('NFC') === source ? composed : composed.normalize('NFD');
}

/** How many of the anchor's prefix and suffix are around `at` in `canonical`, in the source or as rendered. */
function contextKept(canonical: string, { start, end }: Span, anchor: Locatable): number {
  const [prefix, suffix] = [composedText(anchor.prefix), composedText(anchor.suffix)];
  // Markdown makes the source longer than what it renders to.
  const reach = (text: string) => text.length * 4 + 64;
  const before = () => normalizeWhitespace(renderedBetween(canonical, Math.max(0, start - reach(prefix)), start) ?? '');
  const after = () => normalizeWhitespace(renderedBetween(canonical, end, end + reach(suffix)) ?? '');
  return Number(canonical.slice(0, start).endsWith(prefix) || before().endsWith(normalizeWhitespace(prefix)))
    + Number(canonical.startsWith(suffix, end) || after().startsWith(normalizeWhitespace(suffix)));
}

let renderable: { content: string; yes: boolean } | null = null;

/** The text that [start, end) of `content` renders to. Null if it nests too deeply to parse. */
function renderedBetween(content: string, start: number, end: number): string | null {
  if (renderable?.content !== content) renderable = { content, yes: !nestingTooDeep(content) };
  if (!renderable.yes) return null;
  let text = '';
  const visit = (n: MNode) => {
    if (n.position && (endOf(n) <= start || startOf(n) >= end)) return;
    if (n.type === 'break') text += ' ';
    if (n.type === 'text' || n.type === 'inlineCode' || n.type === 'code') {
      const source = content.slice(startOf(n), endOf(n));
      const lead = source.indexOf(n.value);
      if (lead >= 0) {
        const from = startOf(n) + lead;
        text += n.value.slice(Math.max(0, start - from), Math.max(0, end - from));
      } else {
        // Escapes, entities or quote marks: offsets within it can't be told apart.
        text += startOf(n) >= start && endOf(n) <= end ? n.value : content.slice(Math.max(start, startOf(n)), Math.min(end, endOf(n)));
      }
    }
    n.children?.forEach(visit);
    // Blocks are apart in the page.
    if (BLOCKS.has(n.type)) text += ' ';
  };
  // The blocks are in order, so start at the one that holds `start`.
  const blocks: MNode[] = parseDoc(content).children;
  let low = 0;
  for (let high = blocks.length; low < high;) {
    const middle = (low + high) >> 1;
    if (endOf(blocks[middle]) <= start) low = middle + 1;
    else high = middle;
  }
  for (; low < blocks.length && startOf(blocks[low]) < end; low++) visit(blocks[low]);
  return text;
}

const BLOCKS = new Set(['paragraph', 'heading', 'code', 'tableCell']);

/** The anchored span, if `anchor` fits `content` at code point `usv`. */
function spanAtOffset(content: string, { exact, prefix, suffix }: Locatable, usv: number): { start: number; end: number } | null {
  const start = usvToUtf16(content, usv);
  return start >= prefix.length && content.startsWith(prefix + exact + suffix, start - prefix.length)
    ? { start, end: start + exact.length }
    : null;
}

/** `text`, a part of a document, with the line endings and characters of canonical text. */
const composedText = (text: string) => text.replace(/\r\n?/g, '\n').normalize('NFC');

let canonicalCache: { content: string; canonical: string } | null = null;

function canonicalText(content: string): string {
  if (canonicalCache?.content !== content) {
    const canonical = canonicalize(content);
    // The same string when they are equal, so that comparing them is immediate.
    canonicalCache = { content, canonical: canonical === content ? content : canonical };
  }
  return canonicalCache.canonical;
}

/** Texts up to this long are compared again at every position. */
const SHORT_TEXT = 64;

/**
 * Every UTF-16 offset at which non-empty `text` occurs in `content`, in ascending order,
 * overlapping ones included. Each is only looked for when it is asked for.
 */
function* occurrences(content: string, text: string): Generator<number> {
  let at = content.indexOf(text);
  if (at < 0) return;
  if (text.length <= SHORT_TEXT) {
    for (; at >= 0; at = content.indexOf(text, at + 1)) yield at;
    return;
  }
  // Knuth-Morris-Pratt: a long text in a long run of the same character would take
  // quadratic time above. For each start of `text`, how much of it also ends it.
  const borders = new Uint32Array(text.length);
  for (let i = 1, n = 0; i < text.length; i++) {
    while (n > 0 && text.charCodeAt(i) !== text.charCodeAt(n)) n = borders[n - 1];
    if (text.charCodeAt(i) === text.charCodeAt(n)) n++;
    borders[i] = n;
  }
  for (let i = at, n = 0; i < content.length; i++) {
    while (n > 0 && content.charCodeAt(i) !== text.charCodeAt(n)) n = borders[n - 1];
    if (content.charCodeAt(i) === text.charCodeAt(n)) n++;
    if (n === text.length) {
      yield i + 1 - n;
      n = borders[n - 1];
    }
  }
}

/**
 * Which of `offsets` (UTF-16, ascending) is nearest code point `usv` of `content`,
 * in code points, as anchors count them. The earlier one in a tie.
 */
function nearest(content: string, offsets: Iterable<number>, usv: number): number | null {
  let best: number | null = null;
  let bestDistance = Infinity;
  let i = 0;
  let count = 0;
  for (const at of offsets) {
    for (; i < at; count++) i += (content.codePointAt(i) ?? 0) > 0xffff ? 2 : 1;
    const distance = Math.abs(count - usv);
    if (distance < bestDistance) [best, bestDistance] = [at, distance];
    // Later ones are only further away.
    if (count >= usv) break;
  }
  return best;
}

// mdast nodes; kept loose to avoid depending on @types/mdast directly.
// eslint-disable-next-line @typescript-eslint/no-explicit-any
type MNode = any;

const parser = unified().use(remarkParse).use(remarkFrontmatter, ['yaml', 'toml']).use(remarkGfm);
// Every card in the review panel asks about the same document.
let treeCache: { content: string; tree: MNode } | null = null;

function parseDoc(content: string): MNode {
  if (treeCache?.content !== content) treeCache = { content, tree: parser.parse(content) };
  return treeCache.tree;
}

/** A node's text, as `mdast-util-to-string` gives it by default (images by their alt).
 *  Deliberately keeps alt text, unlike `markdownToPlainText` in `anchor.ts`: this only
 *  builds labels and never matches anchors against the DOM. */
function plainText(n: MNode): string {
  if (typeof n.value === 'string' && n.type !== 'html') return n.value;
  if (n.type === 'image' || n.type === 'imageReference') return n.alt ?? '';
  return (n.children ?? []).map(plainText).join('');
}

/**
 * Roughly where an anchor is in canonical text, for labels that can live with a near miss: exactly
 * (see locateAnchor) when it still fits, else the occurrence of `exact` that keeps
 * its prefix or its suffix (the nearest to `start`, when given), else the only
 * occurrence. Null when the text is gone, or is common and has lost both: an
 * unrelated "the" would name the wrong section. Accepting one suggestion rewrites
 * the text beside another on the same line, and the client keeps that one's old
 * prefix and suffix (the server re-anchors it without telling the page), so the
 * exact match fails.
 */
export function approximateAnchor(
  content: string,
  anchor: Locatable,
): number | null {
  const exactly = locateAnchor(content, anchor);
  if (exactly) return exactly.start;
  const { exact, prefix, suffix, start } = anchor;
  if (!exact) return null;
  const all = [...occurrences(content, exact)];
  const keepsContext = all.filter(at =>
    (!!prefix && at >= prefix.length && content.startsWith(prefix, at - prefix.length))
    || (!!suffix && content.startsWith(suffix, at + exact.length)));
  const candidates = keepsContext.length ? keepsContext : all.length === 1 ? all : [];
  return nearest(content, candidates, start ?? 0);
}

/** The UTF-16 offset of code point `usv` in `content` (anchor offsets count code points). */
function usvToUtf16(content: string, usv: number): number {
  const wide = wideCodePoints(content);
  // How many of them are before `usv`.
  let low = 0;
  for (let high = wide.length; low < high;) {
    const middle = (low + high) >> 1;
    if (wide[middle] < usv) low = middle + 1;
    else high = middle;
  }
  return Math.min(usv + low, content.length);
}

// The file and its canonical text: every anchor asks about both.
let wideCache: { content: string; wide: number[] }[] = [];

/** Which code points of `content` take two UTF-16 units, ascending. */
function wideCodePoints(content: string): number[] {
  const cached = wideCache.find(c => c.content === content);
  if (cached) return cached.wide;
  const wide: number[] = [];
  for (const match of content.matchAll(/[\u{10000}-\u{10FFFF}]/gu)) wide.push(match.index - wide.length);
  wideCache = [{ content, wide }, ...wideCache.slice(0, 1)];
  return wide;
}

/**
 * The title of the section a suggestion sits in: the last top-level heading that
 * starts before its anchor, or null when the anchor can't be found or comes before
 * any heading. Tells a review card where in the document the change is.
 */
export function sectionHeading(
  content: string | null,
  anchor: Locatable,
): string | null {
  if (!content) return null;
  const canonical = canonicalText(content);
  const start = certainSpan(content, anchor)?.start ?? approximateAnchor(canonical, anchor);
  if (start === null) return null;
  let title: string | null = null;
  for (const n of parseDoc(canonical).children) {
    if (!n.position || startOf(n) > start) break;
    if (n.type === 'heading') title = plainText(n).replace(/\s+/g, ' ').trim() || null;
  }
  return title;
}

const startOf = (n: MNode): number => n.position.start.offset;
const endOf = (n: MNode): number => n.position.end.offset;

function hits(nodes: MNode[], start: number, end: number): MNode[] {
  const positioned = nodes.filter(n => n.position);
  if (start === end) {
    const at = positioned.find(n => startOf(n) <= start && start <= endOf(n));
    return at ? [at] : [];
  }
  return positioned.filter(n => startOf(n) < end && endOf(n) > start);
}

/**
 * The block(s) containing [start, end): top-level blocks, narrowed to a single list
 * item when the change sits inside one, so a long list doesn't preview whole. Items
 * inside a blockquote aren't narrowed: their source lines carry the quote's `>`.
 * A list is only narrowed into when it holds the whole change (a CLI suggestion
 * anchors a whole line, indentation included, which starts before a nested marker).
 * The range always covers [start, end).
 */
export function affectedRange(content: string, start: number, end: number): { start: number; end: number } {
  return rangeIn(parseDoc(content).children as MNode[], start, end);
}

function rangeIn(top: MNode[], start: number, end: number): { start: number; end: number } {
  const cover = (s: number, e: number) => ({ start: Math.min(s, start), end: Math.max(e, end) });
  const holds = (n: MNode) => startOf(n) <= start && end <= endOf(n);
  let nodes = top;
  for (;;) {
    const hit = hits(nodes, start, end);
    if (hit.length === 0) return { start, end };
    if (hit.length > 1) return cover(startOf(hit[0]), endOf(hit[hit.length - 1]));
    const n = hit[0];
    if (n.type === 'list' && holds(n)) {
      nodes = n.children;
      continue;
    }
    if (n.type === 'listItem') {
      const inner = hits(n.children, start, end);
      if (inner.length === 1 && inner[0].type === 'list' && holds(inner[0])) {
        nodes = inner[0].children;
        continue;
      }
    }
    return cover(startOf(n), endOf(n));
  }
}

/**
 * When [start, end) is exactly one or more items of a list that has other items
 * (give or take surrounding whitespace: a CLI anchor covers the whole line, a
 * nested item's indentation too), the span from the item before them to the item
 * after. Null otherwise.
 */
export function neighbourItems(content: string, at: { start: number; end: number }): { start: number; end: number } | null {
  let start = at.start;
  let end = at.end;
  while (start < end && /\s/.test(content[start])) start++;
  while (end > start && /\s/.test(content[end - 1])) end--;
  if (start === end) return null;
  const find = (nodes: MNode[]): { start: number; end: number } | null => {
    for (const n of nodes) {
      if (!n.position || endOf(n) <= start || startOf(n) >= end) continue;
      if (n.type === 'list') {
        const items = (n.children as MNode[]).filter(c => c.position);
        const first = items.findIndex(c => startOf(c) === start);
        let last = -1;
        for (let i = items.length - 1; i >= 0; i--) if (endOf(items[i]) === end) { last = i; break; }
        if (first >= 0 && last >= first) {
          if (first === 0 && last === items.length - 1) return null;
          return {
            start: startOf(items[Math.max(0, first - 1)]),
            end: endOf(items[Math.min(items.length - 1, last + 1)]),
          };
        }
      }
      // Items inside a blockquote carry its `>` on their later lines: not narrowed into.
      if (n.type !== 'blockquote' && n.children) {
        const r = find(n.children);
        if (r) return r;
      }
    }
    return null;
  };
  return find(parseDoc(content).children as MNode[]);
}

/**
 * Every link reference definition in `content`, with its real destination and
 * title, one per line, so reference links and images in a passage render as they
 * do in the document. (`referenceDefinitionsSource` swaps destinations for `#`,
 * which suits text matching but would break reference images here.)
 */
export function renderDefinitions(content: string): string {
  if (defsCache?.content !== content) defsCache = { content, defs: definitionsOf(parseDoc(content)) };
  return defsCache.defs;
}

function definitionsOf(tree: MNode): string {
  const out: string[] = [];
  const walk = (n: MNode) => {
    if (n.type === 'definition' && typeof n.label === 'string') {
      // Rebuilt from the parsed node rather than sliced, so a definition inside a
      // container doesn't carry its `>` marker.
      const label = n.label.replace(/[ \t\r\n]+/g, ' ');
      const url = String(n.url ?? '').replace(/[<>\\]/g, c => `\\${c}`);
      const title = n.title ? ` "${String(n.title).replace(/["\\]/g, c => `\\${c}`).replace(/\s+/g, ' ')}"` : '';
      // `label` is the source text of the label, escapes included, so it goes back as is.
      out.push(`[${label}]: <${url}>${title}`);
      return;
    }
    n.children?.forEach(walk);
  };
  walk(tree);
  return out.join('\n');
}

/** A line that may be a link reference definition. */
const DEFINITION_LINE = /^[ \t>]*\[[^\]\n]+\]:/m;

/** CommonMark label matching: case-folded, whitespace runs collapsed. */
const labelKey = (label: string) => label.trim().replace(/[ \t\r\n]+/g, ' ').toLowerCase();

/** `defs` without the labels `md` itself defines. */
function withoutLabelsOf(defs: string, md: string): string {
  const own = new Set<string>();
  const walk = (n: MNode) => {
    if (n.type === 'definition' && typeof n.label === 'string') own.add(labelKey(n.label));
    n.children?.forEach(walk);
  };
  walk(parser.parse(md));
  if (!own.size) return defs;
  return defs.split('\n').filter(line => {
    const m = /^\[(.*)\]: </.exec(line);
    return !m || !own.has(labelKey(m[1]));
  }).join('\n');
}

let defsCache: { content: string; defs: string } | null = null;

/**
 * The source range (in `content`) to preview for replacing [start, end) with
 * `replacement`: the affected blocks before accepting, together with those after.
 * An edit can merge blocks (`# Heading` -> `a continuation` joins the paragraph
 * above; dropping a list marker continues the previous item; dropping a closing
 * fence turns what follows into code), so the context is found in the accepted text
 * too and mapped back. Only the neighbourhood of the change is re-parsed, widened
 * until the resulting block ends inside it. Null when that takes more than
 * RESULT_MAX_CHARS: the preview can't say where the result ends.
 */
export function acceptedContext(content: string, start: number, end: number, replacement: string): { start: number; end: number } | null {
  const before = affectedRange(content, start, end);
  const top = (parseDoc(content).children as MNode[]).filter(n => n.position);
  const lo = Math.min(start, before.start);
  const hi = Math.max(end, before.end);
  // Top-level blocks the change touches.
  let first = top.findIndex(n => endOf(n) >= lo);
  if (first < 0) first = top.length;
  let last = -1;
  for (let i = top.length - 1; i >= 0; i--) if (startOf(top[i]) <= hi) { last = i; break; }
  const shift = end - start - replacement.length;
  // Widen by 1, 2, 4, ... neighbouring blocks on each side until the result is inside.
  for (let pad = 1; ; pad *= 2) {
    const f = Math.max(0, first - pad);
    const l = Math.min(top.length - 1, last + pad);
    let ws = lo;
    let we = hi;
    if (f <= l && top.length) {
      ws = Math.min(ws, startOf(top[f]));
      we = Math.max(we, endOf(top[l]));
    }
    // To the start of its line (`lastIndexOf(_, -1)` would find a leading newline).
    if (ws > 0) ws = content.lastIndexOf('\n', ws - 1) + 1;
    const atDocStart = ws === 0;
    const atDocEnd = l >= top.length - 1 || we >= content.length;
    if (atDocEnd) we = content.length;
    if (we - ws > RESULT_MAX_CHARS) return null;
    const windowNew = content.slice(ws, start) + replacement + content.slice(end, we);
    const tree = parser.parse(windowNew) as MNode;
    const after = rangeIn(tree.children, start - ws, start - ws + replacement.length);
    // The resulting block runs to an edge of the window: it may go on past it.
    const openEnd = !atDocEnd && after.end >= windowNew.trimEnd().length;
    const openStart = !atDocStart && after.start <= windowNew.length - windowNew.trimStart().length;
    if ((openEnd || openStart) && (f > 0 || l < top.length - 1)) continue;
    // Back to `content` offsets: text before the change is shared; after it, shifted.
    const afterStart = ws + Math.min(after.start, start - ws);
    const afterEnd = ws + Math.max(after.end, start - ws + replacement.length) + shift;
    return { start: Math.min(before.start, afterStart), end: Math.max(before.end, afterEnd) };
  }
}

function escapeHtml(s: string): string {
  return s.replace(/[&<>"]/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' })[c]!);
}

/**
 * A passage with the document's reference definitions. Prepended, not appended: a
 * passage can end inside an unclosed code fence (a CLI suggestion changing a fence's
 * opening line), which would swallow trailing definitions as code (as in
 * `plainTextWithDefinitions` in anchor.ts). Definitions render to nothing, and the
 * blank line keeps them from joining the passage's first block. A passage that opens
 * with frontmatter keeps it first, so it is still recognised as frontmatter.
 */
function withDefs(md: string, defs: string): string {
  if (!defs || /^(---|\+\+\+)[ \t]*(\n|$)/.test(md)) return md;
  return `${defs}\n\n${md}`;
}

/** Rendered HTML that shows nothing: no text and no image, rule or checkbox. */
const MEDIA_TAG = new RegExp(`<(${[...MEDIA].join('|')})\\b`);

function showsNothing(html: string): boolean {
  return !MEDIA_TAG.test(html) && !html.replace(/<[^>]*>/g, '').replace(/&nbsp;/g, '').trim();
}

function passage(md: string, defs: string, base: LinkBase): string {
  if (!md.trim()) return '';
  // Too deep to render quickly, or at all: shown as source.
  if (nestingTooDeep(md)) return `<pre class="preview-source">${escapeHtml(md)}</pre>`;
  let html: string;
  try {
    html = renderPassage(withDefs(md, defs), base);
  } catch {
    return `<p>${escapeHtml(md)}</p>`;
  }
  // Markdown that renders to nothing (a reference definition, frontmatter) is shown
  // as source, so a deletion never offers Accept over an empty box.
  return showsNothing(html) ? `<pre class="preview-source">${escapeHtml(md)}</pre>` : html;
}

/**
 * Preview a suggestion against the document `content` (null when it isn't loaded):
 * its kind, its two sides as prose, and (with `withResult`) the paragraph it lands
 * in after accepting.
 */
export function suggestionPreview(
  content: string | null,
  anchor: Locatable,
  replacement: string,
  base: LinkBase = '',
  withResult = true,
): SuggestionPreview {
  // Memoized per document text, so re-rendering the review panel (a status change,
  // a suggestion arriving over WS) doesn't redo every card's diff. One document at a
  // time: every caller today previews against `$doc.content`; callers alternating
  // between documents would clear it on each switch.
  if (memo.content !== content) memo = { content, previews: new Map() };
  const key = JSON.stringify([anchor.start, anchor.exact, anchor.prefix, anchor.suffix, replacement, base, withResult]);
  let preview = memo.previews.get(key);
  if (!preview) {
    if (memo.previews.size >= MEMO_MAX) memo.previews.clear();
    preview = buildPreview(content, anchor, replacement, base, withResult);
    memo.previews.set(key, preview);
  }
  return preview;
}

const MEMO_MAX = 500;
let memo: { content: string | null; previews: Map<string, SuggestionPreview> } = { content: null, previews: new Map() };

function buildPreview(
  file: string | null,
  anchor: Locatable,
  replacement: string,
  base: LinkBase,
  withResult: boolean,
): SuggestionPreview {
  const { kind, removed, added, whole } = classifySuggestion(anchor.exact, replacement);
  // What accepting changes is the canonical text of the file.
  const content = file === null ? null : canonicalText(file);
  const at = file === null ? null : certainSpan(file, anchor);
  // Reference links resolve against the document's definitions: the current text
  // against the document as it is, the suggested text against the document as it
  // will be, in case the suggestion edits a definition (Markdown uses the first
  // definition of a label, so prepending the old one would win).
  let defs = '';
  let newDefs = '';
  try {
    defs = content ? renderDefinitions(content) : '';
    newDefs = defs;
    if (DEFINITION_LINE.test(anchor.exact) || DEFINITION_LINE.test(replacement)) {
      newDefs = content !== null && at
        ? definitionsOf(parser.parse(content.slice(0, at.start) + replacement + content.slice(at.end)))
        : withoutLabelsOf(defs, replacement);
    }
  } catch { /* render without them */ }
  const resultHtml = content === null || !at || !withResult ? null : resultParagraph(content, at, replacement, defs, newDefs, base);
  const currentHtml = passage(removed, defs, base);
  const suggestedHtml = passage(added, newDefs, base);
  return {
    kind,
    whole,
    currentHtml,
    suggestedHtml,
    // Link titles carry destinations; compare what's visible.
    sameRendering: kind === 'replace' && removed !== added && visible(currentHtml) === visible(suggestedHtml),
    resultHtml,
    changeHtml: resultHtml === null && kind !== 'replace' && !whole ? changeDiff(anchor.exact, replacement, defs, newDefs, base) : null,
  };
}

/**
 * What a reader can tell apart: link titles (destinations) only show on hover, and
 * every heading level is styled alike in a preview, so neither counts.
 */
const visible = (html: string) => html.replace(/ title="[^"]*"/g, '').replace(/ preview-h[1-6]/g, '');

function changeDiff(exact: string, replacement: string, defs: string, newDefs: string, base: LinkBase): string | null {
  if (exact.length + replacement.length > RESULT_MAX_CHARS) return null;
  try {
    const html = renderPassageDiff(withDefs(exact, defs), withDefs(replacement, newDefs), base)?.html;
    return html === undefined || showsNothing(html) ? null : html;
  } catch {
    return null;
  }
}

const TAB_STOP = 4;

/** Display column after `ws` (spaces and tabs), with CommonMark's tab stop of 4. */
function columnOf(ws: string): number {
  let col = 0;
  for (const c of ws) col = c === '\t' ? col + TAB_STOP - (col % TAB_STOP) : col + 1;
  return col;
}

/** Remove up to `cols` columns of leading spaces and tabs from `line`; a tab cut in two leaves spaces. */
function stripColumns(line: string, cols: number): string {
  let col = 0;
  let i = 0;
  while (i < line.length && col < cols && (line[i] === ' ' || line[i] === '\t')) {
    col = line[i] === '\t' ? col + TAB_STOP - (col % TAB_STOP) : col + 1;
    i++;
  }
  return ' '.repeat(Math.max(0, col - cols)) + line.slice(i);
}

function resultParagraph(
  content: string,
  at: { start: number; end: number },
  replacement: string,
  defs: string,
  newDefs: string,
  base: LinkBase,
): string | null {
  // A preview must never take down the popover or the review panel.
  try {
    let block = acceptedContext(content, at.start, at.end, replacement);
    if (!block) return null;
    let cut = at;
    // A deletion of whole list items would preview as nothing but the struck items:
    // show their neighbours too, so the reader sees what remains.
    // Only an empty replacement: whitespace left behind stays on its own line.
    const items = replacement ? null : neighbourItems(content, at);
    if (items) {
      block = { start: Math.min(block.start, items.start), end: Math.max(block.end, items.end) };
      // Accepting leaves the item's line blank, which would loosen the list and
      // mark every neighbour as reformatted. The preview drops that line, as
      // `verso suggest apply` does, so only the removed items are marked.
      const from = Math.max(content.lastIndexOf('\n', at.start - 1) + 1, block.start);
      // The line ends after the anchor, or inside it when it took the line break.
      const rest = content[at.end - 1] === '\n' ? [''] : /^[ \t]*\n/.exec(content.slice(at.end, block.end));
      if (rest && !content.slice(from, at.start).trim()) cut = { start: from, end: at.end + rest[0].length };
    }
    if (block.end - block.start > RESULT_MAX_CHARS) return null;
    // A nested item starts at its marker, but its later lines keep the document's
    // indentation: dedent them by the item's column so its structure survives.
    const lineStart = content.lastIndexOf('\n', block.start - 1) + 1;
    const lead = content.slice(lineStart, block.start);
    const indent = /^[ \t]*$/.test(lead) ? columnOf(lead) : 0;
    const dedent = (md: string) =>
      indent ? md.split('\n').map((line, i) => (i === 0 ? line : stripColumns(line, indent))).join('\n') : md;
    const before = dedent(content.slice(block.start, block.end));
    const after = dedent(content.slice(block.start, cut.start) + replacement + content.slice(cut.end, block.end));
    const html = renderPassageDiff(withDefs(before, defs), withDefs(after, newDefs), base)?.html;
    // Too deeply nested, or nothing visible changes (a reference definition edited):
    // no paragraph to show.
    return html === undefined || showsNothing(html) ? null : html;
  } catch {
    return null;
  }
}
