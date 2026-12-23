// Prose diff for the Compare view: renders the newer revision as HTML with
// word-level insertions (<ins class="diff-ins">) and deletions (<del class="diff-del">)
// marked inline, and whole added/removed blocks wrapped in <ins|del class="diff-block">.
//
// Blocks (top-level paragraphs, headings, lists, tables, ...) are matched by their
// Markdown source. Changed blocks are paired with a similar removed block of the same
// kind, and the pair is word-diffed on rendered text, so Markdown syntax (backticks,
// asterisks, link URLs) never shows up as a change and the new block keeps its formatting.
// Deleted words are shown as plain text.

import { unified } from 'unified';
import remarkParse from 'remark-parse';
import remarkFrontmatter from 'remark-frontmatter';
import remarkGfm from 'remark-gfm';
import remarkRehype from 'remark-rehype';
import rehypeRaw from 'rehype-raw';
import rehypeSlug from 'rehype-slug';
import rehypeSanitize from 'rehype-sanitize';
import rehypeStringify from 'rehype-stringify';
import { diffSequences, similarity, tokenize, trimMarks, wordDiff, type DiffOp } from './diff';
import { addDirAuto, diffSanitizeSchema, rewriteRelativeUrls, wrapTables, type LinkBase } from './markdown';

// hast nodes; kept loose to avoid depending on @types/hast directly.
// eslint-disable-next-line @typescript-eslint/no-explicit-any
type HNode = any;

/** Minimum token overlap for a removed and an added block to be treated as one edited block. */
const PAIR_MIN_OVERLAP = 0.5;
/** Minimum similarity for an edited block to be word-marked inline rather than shown as removed + added. */
const INLINE_MIN_SIMILARITY = 0.3;
/**
 * In runs too large to score every pair (above PAIR_ALL_LIMIT), each removed block is
 * compared with added blocks within this distance of its proportional position, and
 * with any added block sharing a rare word (see PAIR_RARE_MAX).
 */
const PAIR_WINDOW = 8;
/**
 * In large runs, a content word found in at most this many added blocks marks them as
 * candidates for every removed block containing it, wherever they sit in the run. An
 * edited paragraph usually keeps a few distinctive words, so it finds its partner even
 * when insertions or deletions elsewhere push it far from its proportional position.
 */
const PAIR_RARE_MAX = 4;
/** At most this many far candidates per removed block, those sharing the most rare words. */
const PAIR_RARE_TOP = 16;
/** Elements whose direct children can't be inline content; deletions there get a wrapper. */
const CONTAINERS = new Set(['ul', 'ol', 'table', 'thead', 'tbody', 'tfoot', 'tr', 'dl']);
/** Elements that start a new run of text; a separator keeps their words from fusing. */
const SEPARATED = new Set(['li', 'tr', 'td', 'th', 'br', 'dt', 'dd']);
/**
 * Synthetic boundary between cells, rows, items and line breaks. Not whitespace, so it
 * never merges into a neighbouring whitespace token and boundaries stay aligned.
 */
const SEP = '\u001f';
const SEP_RE = /\u001f/g;

/** Cells and items: a deletion with nowhere else to go is shown inside one. */
const BOXES = new Set(['td', 'th', 'li', 'dt', 'dd']);
/** Elements whose text is never shown (the sanitizer drops them). */
const HIDDEN = new Set(['script', 'style', 'template']);

/**
 * Deepest nesting of lists and blockquotes that gets a prose diff. Parsing alone grows
 * faster than quadratically with list depth (a list 200 levels deep takes ~350 ms to
 * parse on both sides), and the Markdown-to-HTML step overflows the stack past a few
 * thousand blockquote levels. Past this bound callers show the plain old/new layout.
 */
export const MAX_NESTING = 100;

const LIST_MARKER = /(?:[-*+]|\d{1,9}[.)])(?=[ \t]|$)/y;

/**
 * An upper bound on how deeply `md` nests lists and blockquotes, from the source alone
 * (no parse). Every list item or blockquote is opened by its marker on some line. On
 * that line, each level around it is either marked again (`>`, or a list marker) or
 * continued by indentation of at least two columns (a list item's content offset),
 * so the markers plus half the indentation before the last of them is at least the
 * depth of what it opens. Lines without a marker open nothing and are not counted.
 */
export function nestingEstimate(md: string): number {
  let max = 0;
  for (const line of md.split(/\r\n|\r|\n/)) {
    let markers = 0;
    let indent = 0;
    let indentBeforeMarker = 0;
    let col = 0;
    for (let i = 0; i < line.length;) {
      const c = line[i];
      if (c === ' ' || c === '\t') {
        const width = c === '\t' ? 4 - (col % 4) : 1;
        indent += width;
        col += width;
        i++;
        continue;
      }
      let width = 0;
      if (c === '>') {
        width = 1;
      } else {
        LIST_MARKER.lastIndex = i;
        width = LIST_MARKER.exec(line)?.[0].length ?? 0;
      }
      if (!width) break;
      markers++;
      indentBeforeMarker = indent;
      col += width;
      i += width;
    }
    if (markers) max = Math.max(max, markers + Math.floor(indentBeforeMarker / 2));
  }
  return max;
}

/** Whether `md` may nest lists and blockquotes deeper than MAX_NESTING (see `nestingEstimate`). */
export function nestingTooDeep(md: string): boolean {
  return nestingEstimate(md) > MAX_NESTING;
}

/** Nested list items and blockquotes being diffed right now (see `nested`). */
let diffDepth = 0;

/**
 * Diff one level deeper, or return null (the plain old/new layout) past MAX_NESTING.
 * `nestingTooDeep` already bounds Markdown nesting; this also bounds raw HTML.
 */
function nested<T>(diff: () => T): T | null {
  if (diffDepth >= MAX_NESTING) return null;
  diffDepth++;
  try {
    return diff();
  } finally {
    diffDepth--;
  }
}

export interface ProseDiffStats {
  /** Number of separate changes (runs of changed words, or whole added/removed blocks). */
  changes: number;
}

/**
 * A run of a block's visible text: a real text node, or a synthetic SEP separator
 * (`node` null) standing for the boundary before element `before` inside `parent`.
 */
interface TextEntry {
  node: HNode | null;
  parent: HNode;
  text: string;
  before?: HNode;
  /** An inline image, standing in the text as one OBJ character. */
  media?: boolean;
  /**
   * Stands for a nested block diffed on its own (`before`), so deletions of the text
   * around it stay on the side of it they were on. SEP from `flatten`; `markInline`
   * swaps it for a marker of that block.
   */
  skipped?: boolean;
}

/** Stands for an inline image in a block's text, so adding or removing one is a change. */
const OBJ = '\uFFFC';
/**
 * Characters this module uses as markers in diffed text: SEP, OBJ, and a pool of
 * placeholders (U+F000–U+F8FF). Before diffing, `markInline` swaps every document
 * character in this set (icon-font glyphs live in that private-use range, and U+FFFC
 * or U+001F can appear literally) for a pool placeholder, one code unit for one, and
 * restores it on render. Each distinct image (src + alt) takes a pool code after those.
 */
const RESERVED_RE = /[\u001f\uFFFC\uF000-\uF8FF]/g;
const POOL_START = 0xf000;
const POOL_END = 0xf8ff;
const POOL_RE = /[\uF000-\uF8FF]/g;

function flatten(node: HNode, out: TextEntry[], skip?: Set<HNode>) {
  for (const child of node.children ?? []) {
    if (skip?.has(child)) {
      out.push({ node: null, parent: node, text: SEP, before: child, skipped: true });
      continue;
    }
    if (child.type === 'text') {
      out.push({ node: child, parent: node, text: child.value });
    } else if (child.type === 'element' && child.tagName === 'img') {
      out.push({ node: child, parent: node, text: OBJ, media: true });
    } else if (child.type === 'element' && !HIDDEN.has(child.tagName)) {
      if (SEPARATED.has(child.tagName)) out.push({ node: null, parent: node, text: SEP, before: child });
      flatten(child, out, skip);
    }
  }
}

/** Visible text of a block, with separators between cells, rows, items and line breaks. */
function flatText(node: HNode, skip?: Set<HNode>): string {
  if (node.type === 'text') return node.value;
  const out: TextEntry[] = [];
  flatten(node, out, skip);
  return flatOwn(out);
}

/** Text of flattened entries, leaving out the markers for skipped nested blocks. */
function flatOwn(entries: TextEntry[]): string {
  return entries.filter(e => !e.skipped).map(e => e.text).join('');
}

/** Elements that are visible without any text. */
export const MEDIA = new Set(['img', 'hr', 'input', 'video', 'audio', 'picture']);
/** Elements the sanitizer drops along with their content. */
const DROPPED = HIDDEN;

function hasMedia(node: HNode): boolean {
  return node.type === 'element' && !DROPPED.has(node.tagName)
    && (MEDIA.has(node.tagName) || (node.children ?? []).some(hasMedia));
}

/** Visible text, skipping content the sanitizer will drop. */
function visibleText(node: HNode): string {
  if (node.type === 'text') return node.value;
  if (node.type !== 'element' || DROPPED.has(node.tagName)) return '';
  return (node.children ?? []).map(visibleText).join('');
}

/**
 * Whether a block renders anything. Comments, script/style, and blocks left empty once
 * the sanitizer drops their content (an <svg>, say) aren't shown as changes.
 */
function isVisibleBlock(node: HNode): boolean {
  if (node.type === 'text') return node.value.trim() !== '';
  if (node.type !== 'element') return false;
  return visibleText(node).trim() !== '' || hasMedia(node);
}

function isWhitespaceText(node: HNode): boolean {
  return node.type === 'text' && /^\s*$/.test(node.value);
}

function blockKey(node: HNode, src: string): string {
  const start = node.position?.start?.offset;
  const end = node.position?.end?.offset;
  // The source slice misses targets resolved from reference definitions elsewhere
  // (`[site][ref]` with `[ref]: /new`), so the rendered structure is part of the key.
  const structure = node.type === 'element' ? `\u0002${shape({ children: [node] })}` : '';
  if (typeof start === 'number' && typeof end === 'number') return src.slice(start, end) + structure;
  return `${node.tagName ?? node.type}\u0000${flatText(node)}${structure}`;
}

/** Function words that say nothing about whether two paragraphs are the same one. */
const STOP_WORDS = new Set((
  'a about after all also an and any are as at be been before but by can could did do does each for from had has have ' +
  'he her here his how i if in into is it its just more most much ' +
  'me my no not of on only or other our out over she so some such than that the their them then there these they this ' +
  'those to too up us very was we were ' +
  'what when where which who why will with would you your'
).split(' '));

/** Lowercased content words of a block's text (no punctuation, no stop words). */
function contentWords(text: string): string[] {
  const words = tokenize(text).filter(t => /[\p{L}\p{N}]/u.test(t)).map(t => t.toLowerCase());
  const content = words.filter(t => !STOP_WORDS.has(t));
  // A block of nothing but function words ("It is.") is compared on all its words.
  return content.length ? content : words;
}

/** Dice coefficient over content-word multisets; a cheap similarity for pairing blocks. */
function overlap(a: WordBag, b: WordBag): number {
  if (a.size + b.size === 0) return 1;
  // Walk the smaller bag only, so one long block against many short ones stays linear.
  const [small, large] = a.counts.size <= b.counts.size ? [a, b] : [b, a];
  let common = 0;
  for (const [word, n] of small.counts) common += Math.min(n, large.counts.get(word) ?? 0);
  return (2 * common) / (a.size + b.size);
}

/** Word multiset of a block, built once per block. */
interface WordBag {
  counts: Map<string, number>;
  size: number;
}

function wordBag(words: string[]): WordBag {
  const counts = new Map<string, number>();
  for (const w of words) counts.set(w, (counts.get(w) ?? 0) + 1);
  return { counts, size: words.length };
}

function wrapBlock(tag: 'ins' | 'del', node: HNode, extraClass?: string): HNode {
  const className = extraClass ? ['diff-block', extraClass] : ['diff-block'];
  const properties: Record<string, unknown> = { className };
  if (extraClass === 'diff-format') properties.title = 'Formatting changed';
  return { type: 'element', tagName: tag, properties, children: [node] };
}

/** Removed blocks shouldn't contribute heading ids (duplicates, stray permalink anchors). */
function stripIds(node: HNode): HNode {
  if (node.properties?.id !== undefined) delete node.properties.id;
  node.children?.forEach(stripIds);
  return node;
}

function el(tagName: string, children: HNode[], className?: string): HNode {
  return { type: 'element', tagName, properties: className ? { className: [className] } : {}, children };
}

/** Decoding state for the block `markInline` is rendering (see RESERVED_RE). */
interface PoolScope {
  /** Placeholder → the document character it stands for. */
  literals: Map<string, string>;
  /** Placeholder → an image of the old block with that identity (src + alt). */
  images: Map<string, HNode>;
}
const EMPTY_POOL: PoolScope = { literals: new Map(), images: new Map() };
let pool: PoolScope = EMPTY_POOL;

/** Restore document characters swapped for placeholders. */
function decode(text: string): string {
  return text.replace(POOL_RE, c => pool.literals.get(c) ?? c);
}

function mark(tag: 'ins' | 'del', text: string): HNode {
  const children: HNode[] = [];
  let buf = '';
  for (const c of text.replace(SEP_RE, ' ')) {
    const literal = pool.literals.get(c);
    const img = pool.images.get(c);
    if (literal !== undefined) {
      buf += literal;
    } else if (img) {
      // A removed image.
      if (buf) children.push({ type: 'text', value: buf });
      buf = '';
      children.push(structuredClone(img));
    } else {
      buf += c;
    }
  }
  if (buf) children.push({ type: 'text', value: buf });
  return el(tag, children, tag === 'ins' ? 'diff-ins' : 'diff-del');
}

/** A deletion placed directly in a list or table, wrapped so the markup stays valid. */
function structuralDeletion(containerNode: HNode, text: string): HNode {
  const del = mark('del', text);
  switch (containerNode.tagName) {
    case 'ul':
    case 'ol':
      return el('li', [del]);
    case 'dl':
      return el('dd', [del]);
    case 'tr': {
      // A removed header cell stays a header cell.
      const header = containerNode.children?.some((c: HNode) => c.type === 'element' && c.tagName === 'th');
      return el(header ? 'th' : 'td', [del]);
    }
    default: // table, thead, tbody, tfoot
      return el('tr', [el('td', [del])]);
  }
}

interface Piece extends DiffOp {
  /** Deletion that spans whole items or rows; rendered as its own <li>/<td>/<tr>. */
  structural?: boolean;
  /** Deletion at an inline boundary (a line break): shown after it rather than before. */
  after?: boolean;
}

/**
 * Mark word-level changes from `oldBlock` into `newBlock` in place. Returns the number
 * of change runs, or null if the blocks are too different to read well inline.
 */
export function markInline(
  oldBlock: HNode,
  newBlock: HNode,
  skipOld?: Set<HNode>,
  skipNew?: Set<HNode>,
  partners?: Map<HNode, HNode>,
): number | null {
  const entries: TextEntry[] = [];
  flatten(newBlock, entries, skipNew);
  const oldEntries: TextEntry[] = [];
  flatten(oldBlock, oldEntries, skipOld);

  // Swap document characters that collide with the markers for pool placeholders
  // (same placeholder for the same character on both sides, so they still match).
  const toPlaceholder = new Map<string, string>();
  const literals = new Map<string, string>();
  let nextCode = POOL_START;
  let poolFull = false;
  const encode = (text: string) => text.replace(RESERVED_RE, c => {
    let p = toPlaceholder.get(c);
    if (p === undefined) {
      if (nextCode > POOL_END) {
        poolFull = true;
        return c;
      }
      p = String.fromCharCode(nextCode++);
      toPlaceholder.set(c, p);
      literals.set(p, c);
    }
    return p;
  });
  for (const e of [...entries, ...oldEntries]) if (e.node !== null && !e.media) e.text = encode(e.text);
  // Similarity is judged with every image as the same token (a swapped image in an
  // otherwise unchanged block still reads well inline) and without skipped nested
  // blocks (diffed on their own); alignment uses identities and keeps those markers.
  const similarityOld = flatOwn(oldEntries);
  const similarityNew = flatOwn(entries);
  // Each distinct image (by src and alt) gets its own placeholder, the same on both
  // sides, so a surviving image lines up with itself and a replaced one reads as
  // removed + added.
  const imagePlaceholder = new Map<string, string>();
  const images = new Map<string, HNode>();
  for (const [side, list] of [['old', oldEntries], ['new', entries]] as const) {
    for (const e of list) {
      if (!e.media) continue;
      const key = JSON.stringify([e.node.properties?.src ?? '', e.node.properties?.alt ?? '']);
      let p = imagePlaceholder.get(key);
      if (p === undefined) {
        if (nextCode > POOL_END) return null;
        p = String.fromCharCode(nextCode++);
        imagePlaceholder.set(key, p);
      }
      if (side === 'old' && !images.has(p)) images.set(p, e.node);
      e.text = p;
    }
  }
  if (poolFull) return null;
  // Each skipped nested block gets its own marker, shared by an old block and the new
  // block it's paired with (`partners`), so text only aligns around the same block.
  // Markers render as nothing.
  const markerOf = new Map<HNode, string>();
  for (const [side, list] of [['new', entries], ['old', oldEntries]] as const) {
    for (const e of list) {
      if (!e.skipped) continue;
      const key = side === 'old' ? partners?.get(e.before) ?? e.before : e.before;
      let p = markerOf.get(key);
      if (p === undefined) {
        if (nextCode > POOL_END) return null;
        p = String.fromCharCode(nextCode++);
        markerOf.set(key, p);
        literals.set(p, '');
      }
      e.text = p;
    }
  }
  const markerRe = markerOf.size ? new RegExp(`[${[...markerOf.values()].join('')}]`, 'g') : null;
  /** Text without nested-block markers. */
  const bare = (t: string) => (markerRe ? t.replace(markerRe, '') : t);

  const newText = entries.map(e => e.text).join('');
  if (!newText.trim()) return null;
  if (similarity(wordDiff(similarityOld, similarityNew)) < INLINE_MIN_SIMILARITY) return null;
  const ops = wordDiff(oldEntries.map(e => e.text).join(''), newText, { phrases: true });

  const pieces: Piece[][] = entries.map(() => []);
  const isContainer = (i: number) => CONTAINERS.has(entries[i].parent.tagName);
  // A real text node inside inline content: deleted words can sit here as <del>.
  const isPlain = (i: number) =>
    entries[i].node !== null && !entries[i].media && !isContainer(i) && entries[i].text.trim() !== '';
  let ei = 0;
  let off = 0;
  // Deletions waiting for the next plain text node. Only whitespace and separators
  // are consumed while they wait, so they stay in the right place visually.
  let pending: Piece[] = [];

  // The most recent cell or item entered. Deletions still pending when the walk
  // leaves it (the new cell or item has no text left) are shown inside it.
  let lastBox: HNode | null = null;
  const boxDeletions = new Map<HNode, Piece[]>();
  const flushIntoBox = () => {
    if (!lastBox) return false;
    const bucket = boxDeletions.get(lastBox);
    if (bucket) bucket.push(...pending);
    else boxDeletions.set(lastBox, pending);
    pending = [];
    return true;
  };
  const enter = (i: number) => {
    ei = i;
    off = 0;
    const entry = entries[i];
    if (entry.node === null && BOXES.has(entry.before.tagName)) {
      if (pending.length) flushIntoBox();
      lastBox = entry.before;
    }
    // A skipped nested block takes them too: they came before it. (Its marker's parent
    // is the list item, not in CONTAINERS, so deletions right after the block take the
    // inline-boundary path in the loop below and are shown after it.)
    if (pending.length && (isPlain(i) || entry.media || entry.skipped)) {
      pieces[i].push(...pending);
      pending = [];
    }
  };
  if (entries.length) enter(0);

  let changes = 0;
  let inChange = false;
  for (const op of ops) {
    // Count runs of visible changes; whitespace-only edits leave no mark.
    if (op.type === 'equal') {
      inChange = false;
    } else if (!inChange && bare(op.text).replace(SEP_RE, '').trim()) {
      inChange = true;
      changes++;
    }

    if (op.type === 'delete') {
      const atEnd = off === entries[ei].text.length;
      if (isPlain(ei) && !atEnd) {
        pieces[ei].push({ type: 'delete', text: op.text });
      } else if (/[\n\u001f]/.test(op.text) && (isContainer(ei) || (atEnd && ei + 1 < entries.length && isContainer(ei + 1)))) {
        // Whole items/rows were removed: show them as their own item/row at the
        // container boundary (pushed ahead of that entry's own text).
        pieces[isContainer(ei) ? ei : ei + 1].push({ type: 'delete', text: op.text, structural: true });
      } else if (isPlain(ei)) {
        // At the end of a text node: keep the deletion with the text it follows.
        pieces[ei].push({ type: 'delete', text: op.text });
      } else if (entries[ei].media) {
        // Next to an image: before it (off 0) or after it, in op order.
        pieces[ei].push({ type: 'delete', text: op.text });
      } else if (entries[ei].node === null && !isContainer(ei)) {
        // At an inline boundary (a line break): before or after it, where it was.
        pieces[ei].push({ type: 'delete', text: op.text, after: atEnd });
      } else {
        pending.push({ type: 'delete', text: op.text });
      }
      continue;
    }
    let text = op.text;
    while (text) {
      if (off === entries[ei].text.length) {
        if (ei + 1 >= entries.length) return null; // ops don't line up with the tree
        enter(ei + 1);
        continue;
      }
      const take = Math.min(entries[ei].text.length - off, text.length);
      pieces[ei].push({ type: op.type, text: text.slice(0, take) });
      off += take;
      text = text.slice(take);
    }
  }
  if (pending.length && !flushIntoBox()) {
    // Nothing plain followed: removed trailing items/rows, or text at the very end.
    const last = entries.length - 1;
    const structural = isContainer(last);
    const after = entries[last].node === null && !structural;
    pieces[last].push(...pending.map(p => ({ ...p, structural, after })));
  }

  const replacements = new Map<HNode, HNode[]>();
  const insertions = new Map<HNode, HNode[]>();
  const insertionsAfter = new Map<HNode, HNode[]>();
  const parents = new Set<HNode>();
  pool = { literals, images };
  entries.forEach((entry, i) => {
    const nodes: HNode[] = [];
    if (entry.media) {
      // An image in the new block: unchanged, replaced (same position, different
      // image), or added.
      for (const p of pieces[i]) {
        if (p.type === 'equal') {
          nodes.push(entry.node);
        } else if (p.type === 'insert') {
          nodes.push(el('ins', [entry.node], 'diff-ins'));
        } else if (!/^[\s\u001f]*$/.test(bare(p.text))) {
          // Words deleted next to the image, as sibling markers in their place.
          for (const q of trimMarks([p])) {
            nodes.push(q.type === 'equal' ? { type: 'text', value: decode(q.text) } : mark('del', q.text));
          }
        }
      }
      if (!nodes.includes(entry.node) && !nodes.some(n => n.children?.[0] === entry.node)) nodes.push(entry.node);
      replacements.set(entry.node, nodes);
      parents.add(entry.parent);
      return;
    }
    const container: HNode | null = isContainer(i) ? entry.parent : null;
    const render = (list: Piece[]): HNode[] => {
      const nodes: HNode[] = [];
      let run: DiffOp[] = [];
      const flushRun = () => {
        for (const p of trimMarks(run)) {
          if (p.type === 'equal') {
            if (entry.node !== null) nodes.push({ type: 'text', value: decode(p.text) });
          } else if (p.type === 'insert') {
            if (entry.node !== null) nodes.push(mark('ins', p.text));
          } else if (entry.node !== null || !container) {
            nodes.push(mark('del', p.text));
          } else {
            nodes.push(structuralDeletion(container, p.text));
          }
        }
        run = [];
      };
      for (const p of list) {
        // Deleted whitespace-only runs are dropped; elsewhere, edge whitespace on a
        // deletion stays visible as plain text next to the struck words.
        if (p.type === 'delete' && /^[\s\u001f]*$/.test(bare(p.text))) continue;
        if (p.structural && container) {
          flushRun();
          nodes.push(structuralDeletion(container, p.text.replace(SEP_RE, ' ').trim()));
        } else {
          run.push(p);
        }
      }
      flushRun();
      return nodes;
    };
    if (entry.node === null) {
      const before = render(pieces[i].filter(p => !p.after));
      const afterNodes = render(pieces[i].filter(p => p.after));
      if (before.length) insertions.set(entry.before, [...(insertions.get(entry.before) ?? []), ...before]);
      if (afterNodes.length) insertionsAfter.set(entry.before, [...(insertionsAfter.get(entry.before) ?? []), ...afterNodes]);
    } else {
      replacements.set(entry.node, render(pieces[i]));
    }
    parents.add(entry.parent);
  });
  for (const parent of parents) {
    parent.children = parent.children.flatMap((c: HNode) =>
      [...(insertions.get(c) ?? []), ...(replacements.get(c) ?? [c]), ...(insertionsAfter.get(c) ?? [])]);
  }
  for (const [box, dels] of boxDeletions) {
    for (const p of dels) {
      const text = bare(p.text).replace(SEP_RE, ' ').trim();
      if (text) box.children = [...(box.children ?? []), mark('del', text)];
    }
  }
  pool = EMPTY_POOL;
  spaceInsertionsAfterDeletions(newBlock);
  return changes;
}

/**
 * Tag each insertion that directly follows a deletion in reading order, even across
 * element boundaries (`<del>old</del><a><ins>new</ins></a>`), so CSS can keep a gap
 * between them. A plain `del + ins` sibling selector misses those cases.
 */
function spaceInsertionsAfterDeletions(block: HNode) {
  let afterDel = false;
  const visit = (n: HNode) => {
    if (n.type === 'text') {
      if (n.value !== '') afterDel = false;
      return;
    }
    if (n.type !== 'element') return;
    const cls: string[] = n.properties?.className ?? [];
    if (n.tagName === 'del' && cls.includes('diff-del')) {
      afterDel = true;
      return;
    }
    if (n.tagName === 'ins' && cls.includes('diff-ins')) {
      if (afterDel) n.properties.className = [...cls, 'diff-after-del'];
      afterDel = false;
      return;
    }
    n.children?.forEach(visit);
  };
  visit(block);
}

function rowsOf(table: HNode): HNode[] {
  const rows: HNode[] = [];
  const visit = (n: HNode) => {
    for (const c of n.children ?? []) {
      if (c.type !== 'element') continue;
      if (c.tagName === 'tr') rows.push(c);
      else if (c.tagName === 'thead' || c.tagName === 'tbody' || c.tagName === 'tfoot') visit(c);
    }
  };
  visit(table);
  return rows;
}

function parentOf(root: HNode, child: HNode): HNode | null {
  for (const c of root.children ?? []) {
    if (c === child) return root;
    const found = c.children ? parentOf(c, child) : null;
    if (found) return found;
  }
  return null;
}

type Mark = 'ins' | 'del' | 'format';

/** Wrap children in a marker: inserted, removed, or (for same text) formatting changed. */
function wrapAll(children: HNode[], m: Mark): HNode {
  if (m === 'format') {
    const node = el('ins', children, 'diff-format');
    node.properties.title = 'Formatting changed';
    return node;
  }
  return el(m, children, m === 'ins' ? 'diff-ins' : 'diff-del');
}

/** Mark the content of every cell in a row. */
function markRow(row: HNode, m: Mark): HNode {
  for (const cell of row.children ?? []) {
    if (cell.type === 'element' && cell.children?.length) cell.children = [wrapAll(cell.children, m)];
  }
  return row;
}

/** Mark the content of a list item. */
function markItem(item: HNode, m: Mark): HNode {
  if (item.children?.length) item.children = [wrapAll(item.children, m)];
  return item;
}

/**
 * Element structure that text alone misses: tag names plus checkbox state, link
 * targets and image sources. Lets rows and items that differ only in formatting pair up.
 */
function shape(node: HNode): string {
  const parts: string[] = [];
  const visit = (n: HNode) => {
    if (n.type !== 'element') return;
    const p = n.properties ?? {};
    parts.push(`${n.tagName}${p.checked ? '[x]' : ''}${p.href ? `(${p.href})` : ''}${p.src ? `(${p.src})` : ''}`);
    n.children?.forEach(visit);
  };
  node.children?.forEach(visit);
  return parts.join(' ');
}

/**
 * Exact text of every code span and code block. Whitespace there is meaningful, so
 * it must match exactly even when prose whitespace is ignored.
 */
function codeText(node: HNode): string {
  const parts: string[] = [];
  const visit = (n: HNode) => {
    if (n.type !== 'element') return;
    if (n.tagName === 'code' || n.tagName === 'pre') parts.push(flatText(n));
    else n.children?.forEach(visit);
  };
  visit(node);
  return parts.join('\u0003');
}

/** True when code in the two blocks differs in whitespace that the word diff treats as equal. */
function codeSpacingChanged(oldBlock: HNode, newBlock: HNode): boolean {
  const a = codeText(oldBlock);
  const b = codeText(newBlock);
  return a !== b && wordDiff(a, b).some(op => op.type === 'equal' && op.old !== undefined);
}

const itemKey = (node: HNode) => `${normalizeSpace(flatText(node))}\u0002${shape(node)}\u0003${codeText(node)}`;

/**
 * Diff a sequence of rows or list items: unchanged items are matched by text and
 * structure, edited items are compared with `pair`, and removed items are passed to
 * `place` (with the new item they precede, or null at the end) to be shown struck
 * through where they were. Items whose words are unchanged are flagged as formatting.
 */
function markItems(
  oldItems: HNode[],
  newItems: HNode[],
  wrap: (item: HNode, m: Mark) => HNode,
  pair: (oldItem: HNode, newItem: HNode) => number | null,
  place: (removed: HNode[], before: HNode | null) => void,
  keyOld: (item: HNode) => string = itemKey,
  keyNew: (item: HNode) => string = itemKey,
): number {
  const ops = diffSequences(oldItems.map(keyOld), newItems.map(keyNew));
  let changes = 0;
  for (let k = 0; k < ops.length;) {
    if (ops[k].type === 'equal') {
      // Matched on a narrower key (a table's shared columns) but not identical: diff them.
      const o = oldItems[ops[k].a!];
      const n = newItems[ops[k].b!];
      if (keyOld !== itemKey && itemKey(o) !== itemKey(n)) changes += pair(o, n) ?? 0;
      k++;
      continue;
    }
    const dels: HNode[] = [];
    const adds: HNode[] = [];
    while (k < ops.length && ops[k].type !== 'equal') {
      if (ops[k].type === 'delete') dels.push(oldItems[ops[k].a!]);
      else adds.push(newItems[ops[k].b!]);
      k++;
    }
    const nextNew = k < ops.length ? newItems[ops[k].b!] : null;
    const paired = Math.min(dels.length, adds.length);
    for (let p = 0; p < paired; p++) {
      const inline = pair(dels[p], adds[p]);
      if (inline === null) {
        place([wrap(stripIds(dels[p]), 'del')], adds[p]);
        wrap(adds[p], 'ins');
        changes++;
      } else if (inline === 0) {
        wrap(adds[p], 'format');
        changes++;
      } else {
        changes += inline;
      }
    }
    for (let p = paired; p < adds.length; p++) {
      wrap(adds[p], 'ins');
      changes++;
    }
    if (dels.length > paired) {
      place(dels.slice(paired).map(d => wrap(stripIds(d), 'del')), nextNew);
      changes += dels.length - paired;
    }
  }
  return changes;
}

const normalizeSpace = (s: string) => s.replace(/\s+/g, ' ').trim();
const sameIgnoringSpace = (a: string, b: string) => normalizeSpace(a) === normalizeSpace(b);

const cellsOf = (row: HNode): HNode[] =>
  (row.children ?? []).filter((c: HNode) => c.type === 'element' && (c.tagName === 'td' || c.tagName === 'th'));

/**
 * Table-wide column correspondence. Header cells are aligned by content; where a run
 * of changed headers has a different number of old and new columns (a column removed
 * next to a renamed one), the columns are paired to agree with the body cells most,
 * keeping their order: `A | B | C` → `A | X` with body `1 | 2 | 3` → `1 | 3` pairs
 * C with X and removes B.
 */
function alignColumns(oldRows: HNode[], newRows: HNode[]): ColumnMap {
  const oldHead = cellsOf(oldRows[0]);
  const newHead = cellsOf(newRows[0]);
  if (oldHead.length === newHead.length) return oldHead.map((_, i) => [i, i]);
  const oldBody = oldRows.slice(1).map(r => cellsOf(r).map(c => normalizeSpace(flatText(c))));
  const newBody = newRows.slice(1).map(r => cellsOf(r).map(c => normalizeSpace(flatText(c))));
  // How many body cells two columns share. Rows are compared by text, as a multiset,
  // so inserted or removed rows don't throw the count off.
  // Each old column's cell multiset is built once.
  const oldColumnCounts = new Map<number, Map<string, number>>();
  const columnCounts = (o: number) => {
    let counts = oldColumnCounts.get(o);
    if (!counts) {
      counts = new Map();
      for (const row of oldBody) if (row[o] !== undefined) counts.set(row[o], (counts.get(row[o]) ?? 0) + 1);
      oldColumnCounts.set(o, counts);
    }
    return counts;
  };
  const agreement = (o: number, n: number) => {
    const counts = new Map(columnCounts(o));
    let same = 0;
    for (const row of newBody) {
      const c = row[n] === undefined ? 0 : counts.get(row[n]) ?? 0;
      if (c > 0) {
        same++;
        counts.set(row[n], c - 1);
      }
    }
    return same;
  };

  const ops = diffSequences(oldHead.map(itemKey), newHead.map(itemKey));
  const map: ColumnMap = [];
  for (let k = 0; k < ops.length;) {
    if (ops[k].type === 'equal') {
      map.push([ops[k].a!, ops[k].b!]);
      k++;
      continue;
    }
    const dels: number[] = [];
    const adds: number[] = [];
    while (k < ops.length && ops[k].type !== 'equal') {
      if (ops[k].type === 'delete') dels.push(ops[k].a!);
      else adds.push(ops[k].b!);
      k++;
    }
    // Order-preserving matching of size min(|dels|, |adds|) with the most agreement;
    // ties keep the leftmost pairing.
    const m = dels.length;
    const n = adds.length;
    const pairs: [number, number][] = [];
    if (m * n * Math.max(1, oldBody.length + newBody.length) > COLUMN_WORK_LIMIT) {
      // Too big to score: pair leftmost, like a plain cell alignment.
      for (let i = 0; i < Math.min(m, n); i++) pairs.push([i, i]);
    } else {
      // Scores computed once per pair, then a DP over them.
      const score = dels.map(d => adds.map(a => agreement(d, a)));
      const cell = (i: number, j: number) => score[i - 1][j - 1] + 1e-6 * (m + n - i - j);
      const best: Float64Array[] = Array.from({ length: m + 1 }, () => new Float64Array(n + 1));
      for (let i = 1; i <= m; i++) {
        for (let j = 1; j <= n; j++) {
          // Either pair dels[i-1] with adds[j-1], or leave one of them unpaired.
          best[i][j] = Math.max(best[i - 1][j - 1] + cell(i, j), best[i - 1][j], best[i][j - 1]);
        }
      }
      for (let i = m, j = n; i > 0 && j > 0;) {
        if (best[i][j] === best[i - 1][j - 1] + cell(i, j)) {
          pairs.push([i - 1, j - 1]);
          i--;
          j--;
        } else if (best[i][j] === best[i - 1][j]) {
          i--;
        } else {
          j--;
        }
      }
      pairs.reverse();
    }
    // Emit in column order: unpaired old columns sit where they were.
    const pairedDel = new Map(pairs.map(([di, ai]) => [di, ai]));
    const pairedAdd = new Set(pairs.map(([, ai]) => ai));
    let nextAdd = 0;
    for (let di = 0; di < m; di++) {
      const ai = pairedDel.get(di);
      if (ai === undefined) {
        map.push([dels[di], null]);
        continue;
      }
      for (; nextAdd < ai; nextAdd++) if (!pairedAdd.has(nextAdd)) map.push([null, adds[nextAdd]]);
      map.push([dels[di], adds[ai]]);
      nextAdd = ai + 1;
    }
    for (; nextAdd < n; nextAdd++) if (!pairedAdd.has(nextAdd)) map.push([null, adds[nextAdd]]);
  }
  return map;
}

/**
 * An edited row, diffed cell by cell so words never match across columns. Rows with
 * the same number of cells are aligned by position; otherwise cells are aligned by
 * content, and removed cells stay in their own th/td in their original order.
 */
/**
 * Above this many (removed × added columns × body rows) units of work, columns in a
 * changed header run are paired leftmost instead of by body-cell agreement.
 */
const COLUMN_WORK_LIMIT = 500_000;

/** A column correspondence: [old index, new index], with null for an added or removed column. */
type ColumnMap = [number | null, number | null][];

/**
 * Align two rows' cells: by position when the count is unchanged, otherwise by
 * content (LCS on cell keys, pairing leftover cells in order within each change).
 */
function alignCells(oldCells: HNode[], newCells: HNode[]): ColumnMap {
  if (oldCells.length === newCells.length) return oldCells.map((_, i) => [i, i]);
  const ops = diffSequences(oldCells.map(itemKey), newCells.map(itemKey));
  const map: ColumnMap = [];
  for (let k = 0; k < ops.length;) {
    if (ops[k].type === 'equal') {
      map.push([ops[k].a!, ops[k].b!]);
      k++;
      continue;
    }
    const dels: number[] = [];
    const adds: number[] = [];
    while (k < ops.length && ops[k].type !== 'equal') {
      if (ops[k].type === 'delete') dels.push(ops[k].a!);
      else adds.push(ops[k].b!);
      k++;
    }
    const paired = Math.min(dels.length, adds.length);
    for (let p = 0; p < paired; p++) map.push([dels[p], adds[p]]);
    for (const b of adds.slice(paired)) map.push([null, b]);
    for (const a of dels.slice(paired)) map.push([a, null]);
  }
  return map;
}

/**
 * An edited row, diffed cell by cell so words never match across columns. `columns`
 * is the table-wide column correspondence (from the header row); it's used when the
 * row has the header's shape, so every row agrees on which column was added or
 * removed. Otherwise the row's cells are aligned on their own.
 */
function markRowCells(oldRow: HNode, newRow: HNode, columns?: ColumnMap): number {
  const oldCells = cellsOf(oldRow);
  const newCells = cellsOf(newRow);
  const header = newCells.some(c => c.tagName === 'th');
  let changes = 0;

  const editCell = (oldCell: HNode, newCell: HNode) => {
    if (itemKey(oldCell) === itemKey(newCell)) return;
    const inline = flatText(newCell).trim() ? markInline(oldCell, newCell) : null;
    if (inline === null) {
      // Too different (or emptied): the old content (images included) struck through,
      // then the new content.
      const removed = isVisibleBlock(oldCell) && oldCell.children?.length ? [wrapAll(stripIds(oldCell).children, 'del')] : [];
      const added = isVisibleBlock(newCell) && newCell.children?.length ? [wrapAll(newCell.children, 'ins')] : [];
      const gap = removed.length && added.length ? [{ type: 'text', value: ' ' }] : [];
      newCell.children = [...removed, ...gap, ...added];
      changes++;
    } else if (inline === 0) {
      if (newCell.children?.length) newCell.children = [wrapAll(newCell.children, 'format')];
      changes++;
    } else {
      changes += inline;
    }
  };

  const fits = (map: ColumnMap) =>
    map.filter(([o]) => o !== null).length === oldCells.length && map.filter(([, n]) => n !== null).length === newCells.length;
  const map = columns && fits(columns) ? columns : alignCells(oldCells, newCells);
  if (map.every(([o, n], i) => o === i && n === i)) {
    oldCells.forEach((c, i) => editCell(c, newCells[i]));
    return changes;
  }

  const out: HNode[] = [];
  for (const [o, n] of map) {
    if (o !== null && n !== null) {
      editCell(oldCells[o], newCells[n]);
      out.push(newCells[n]);
    } else if (n !== null) {
      const a = newCells[n];
      if (a.children?.length) a.children = [wrapAll(a.children, 'ins')];
      out.push(a);
      changes++;
    } else if (o !== null) {
      const d = oldCells[o];
      out.push(el(header ? 'th' : 'td', d.children?.length ? [wrapAll(stripIds(d).children, 'del')] : []));
      changes++;
    }
  }
  // Rebuild the row: surviving and removed cells in order, keeping non-cell children.
  const others = (newRow.children ?? []).filter((c: HNode) => !newCells.includes(c));
  newRow.children = [...out, ...others.filter((c: HNode) => c.type !== 'text' || c.value.trim())];
  return changes;
}

/**
 * Lay a row out in the table-wide column order: `side` says which revision the row
 * comes from; columns that side lacks get an empty cell. Rows that don't have that
 * side's header shape are left alone.
 */
function reshapeRow(row: HNode, columns: ColumnMap, side: 'old' | 'new') {
  if (columns.every(([o, n], i) => o === i && n === i)) return;
  const cells = cellsOf(row);
  const pick = (pair: [number | null, number | null]) => (side === 'new' ? pair[1] : pair[0]);
  if (cells.length !== columns.filter(c => pick(c) !== null).length) return;
  const tag = cells.some(c => c.tagName === 'th') ? 'th' : 'td';
  const others = (row.children ?? []).filter((c: HNode) => !cells.includes(c) && (c.type !== 'text' || c.value.trim()));
  row.children = [...columns.map(c => {
    const i = pick(c);
    return i === null ? el(tag, []) : cells[i];
  }), ...others];
}

/** Table diff, row by row. Returns null if the new table has no rows. */
function markTable(oldTable: HNode, newTable: HNode): number | null {
  const newRows = rowsOf(newTable);
  if (newRows.length === 0) return null;
  const oldRows = rowsOf(oldTable);
  // One column correspondence for the whole table, from the header rows.
  const columns = oldRows.length ? alignColumns(oldRows, newRows) : undefined;
  const placements: [HNode[], HNode | null][] = [];
  // Rows are matched on the columns both sides share, so removing a column doesn't
  // make every row look different (and get paired by position instead).
  const shared = columns?.filter(([o, n]) => o !== null && n !== null) ?? [];
  const reshaped = !!columns && shared.length !== columns.length;
  const rowKey = (side: 'old' | 'new') => (row: HNode) => {
    const cells = cellsOf(row);
    if (!reshaped || !columns) return itemKey(row);
    const own = columns.filter(c => (side === 'old' ? c[0] : c[1]) !== null).length;
    if (cells.length !== own) return itemKey(row);
    return shared.map(([o, n]) => itemKey(cells[(side === 'old' ? o : n)!])).join('\u0004');
  };
  // Wholly added or removed rows also follow the column map, with empty cells for
  // columns that side doesn't have, so their values stay under the right headers.
  const wrapRow = (row: HNode, m: Mark) => {
    markRow(row, m);
    if (columns && m !== 'format') reshapeRow(row, columns, m === 'ins' ? 'new' : 'old');
    return row;
  };
  const changes = markItems(oldRows, newRows, wrapRow, (a, b) => markRowCells(a, b, columns), (removed, before) =>
    placements.push([removed, before]), rowKey('old'), rowKey('new'));
  for (const [removed, before] of placements) {
    if (before) {
      const parent = parentOf(newTable, before)!;
      parent.children.splice(parent.children.indexOf(before), 0, ...removed);
      continue;
    }
    // Trailing removed rows belong in the body, even if only the header row is left.
    let body = newTable.children.find((c: HNode) => c.type === 'element' && c.tagName === 'tbody');
    if (!body) {
      body = el('tbody', []);
      newTable.children.push(body);
    }
    body.children.push(...removed);
  }
  return changes;
}

const isList = (n: HNode) => n.type === 'element' && (n.tagName === 'ul' || n.tagName === 'ol');
const itemsOf = (list: HNode): HNode[] => (list.children ?? []).filter((c: HNode) => c.type === 'element' && c.tagName === 'li');

/** List diff, item by item (direct <li> children). Returns null if the new list is empty. */
function markList(oldList: HNode, newList: HNode): number | null {
  const newItems = itemsOf(newList);
  if (newItems.length === 0) return null;
  const oldItems = itemsOf(oldList);
  const placements: [HNode[], HNode | null][] = [];
  const changes = markItems(oldItems, newItems, markItem, (o, n) => nested(() => markListItem(o, n)), (removed, before) =>
    placements.push([removed, before]));
  for (const [removed, before] of placements) {
    if (before) newList.children.splice(newList.children.indexOf(before), 0, ...removed);
    else newList.children.push(...removed);
  }
  // Removed items now sit among the new ones and would take over their counters: in
  // an ordered list, number each item explicitly, a removed one as it was and the
  // others as they will be.
  if (placements.length && newList.tagName === 'ol' && oldList.tagName === 'ol' && !newList.properties?.reversed && !oldList.properties?.reversed) {
    const startOf = (list: HNode) => {
      const n = Number(list.properties?.start ?? 1);
      return Number.isFinite(n) ? n : 1;
    };
    const removed = new Set(placements.flatMap(([items]) => items));
    newItems.forEach((li, i) => { li.properties = { ...li.properties, value: startOf(newList) + i }; });
    oldItems.forEach((li, i) => {
      if (removed.has(li)) li.properties = { ...li.properties, value: startOf(oldList) + i };
    });
  }
  return changes;
}

/**
 * An edited list item: its own text is word-diffed, and nested lists are diffed item
 * by item (so a removed nested item never fuses into its neighbour).
 */
function markListItem(oldItem: HNode, newItem: HNode): number | null {
  // Nested lists, tables and blockquotes are diffed by their own structure; the item's own text
  // (everything else) is word-diffed.
  const isNested = (n: HNode) => isList(n) || (n.type === 'element' && (n.tagName === 'table' || n.tagName === 'blockquote'));
  const oldNested: HNode[] = (oldItem.children ?? []).filter(isNested);
  const newNested: HNode[] = (newItem.children ?? []).filter(isNested);
  const skipOld = new Set(oldNested);
  const skipNew = new Set(newNested);
  // Pair nested blocks of the same kind in order (lists with lists, tables with tables).
  const kindOf = (n: HNode) => (n.tagName === 'table' || n.tagName === 'blockquote' ? n.tagName : 'list');
  const partners = new Map<HNode, HNode>();
  const usedNew = new Set<HNode>();
  for (const o of oldNested) {
    const n = newNested.find(c => !usedNew.has(c) && kindOf(c) === kindOf(o));
    if (!n) continue;
    usedNew.add(n);
    partners.set(o, n);
  }
  const ownText = flatText(oldItem, skipOld).trim() || flatText(newItem, skipNew).trim();
  const own = ownText ? markInline(oldItem, newItem, skipOld, skipNew, partners) : 0;
  if (own === null) return null;
  let changes = own;

  const markAll = (block: HNode, m: 'ins' | 'del') => {
    // Only removed blocks lose their ids; added ones keep them for links and footnotes.
    const strip = (n: HNode) => (m === 'del' ? stripIds(n) : n);
    if (block.tagName === 'table') rowsOf(block).forEach(r => markRow(strip(r), m));
    else if (block.tagName === 'blockquote') {
      if (block.children?.length) block.children = [el(m, strip(block).children, 'diff-block')];
    } else itemsOf(block).forEach(li => markItem(strip(li), m));
  };
  const elementsOf = (n: HNode): HNode[] => (n.children ?? []).filter((c: HNode) => c.type === 'element');
  const oldElements = elementsOf(oldItem);
  const newElements = elementsOf(newItem);
  for (const o of oldNested) {
    const kind = kindOf(o);
    const n = partners.get(o);
    if (!n) {
      markAll(o, 'del');
      // Keep it where it was relative to its siblings: before the new item's element
      // that now sits at its old position (so a removed nested list between two
      // paragraphs stays between them), or at the end.
      const k = oldElements.indexOf(o);
      const anchor = k >= 0 ? newElements[k] : undefined;
      const at = anchor ? newItem.children.indexOf(anchor) : -1;
      if (at >= 0) newItem.children.splice(at, 0, o);
      else newItem.children.push(o);
      changes++;
      continue;
    }
    const c = kind === 'table' ? markTable(o, n)
      : kind === 'blockquote' ? diffChildren(o, n, sources.old, sources.new)
      : markList(o, n);
    if (c === null) {
      markAll(n, 'ins');
      changes++;
    } else {
      changes += c;
    }
  }
  for (const n of newNested) {
    if (usedNew.has(n)) continue;
    markAll(n, 'ins');
    changes++;
  }
  return changes;
}

/** Blocks diffed item by item (rows, list items) rather than as one run of text. */
const STRUCTURED = new Set(['table', 'ul', 'ol', 'blockquote']);
const STRUCTURED_MIN_OVERLAP = 0.2;
const PAIR_WEAK_OVERLAP = 0.3;
const PAIR_WEAK_SIMILARITY = 0.4;

/** Above this many removed × added blocks in one run, only nearby candidates are scored. */
const PAIR_ALL_LIMIT = 4096;

/** How many pairs of blocks `pairBlocks` has scored, for tests to check its cost by. */
export const pairWork = { scored: 0 };

/**
 * Pair removed blocks with added blocks of the same kind, best match first. A pair is
 * only accepted if it can be word-marked inline, so a weak match never blocks the
 * real partner of either block. Pairs may cross (a swapped paragraph still pairs).
 */
function pairBlocks(dels: HNode[], adds: HNode[]): Map<number, number> {
  const delText = dels.map(d => flatText(d));
  const addText = adds.map(a => flatText(a));
  const delWords = delText.map(t => wordBag(contentWords(t)));
  const addWords = addText.map(t => wordBag(contentWords(t)));
  const candidates: { di: number; ai: number; score: number; dist: number }[] = [];
  // Word-level similarity per (di, ai), computed at most once per pair.
  const simCache = new Map<number, number>();
  const sim = (di: number, ai: number) => {
    const key = di * adds.length + ai;
    let v = simCache.get(key);
    if (v === undefined) {
      v = similarity(wordDiff(delText[di], addText[ai]));
      simCache.set(key, v);
    }
    return v;
  };
  const all = dels.length * adds.length <= PAIR_ALL_LIMIT;
  // Added blocks containing each rare content word (large runs only).
  const rare = new Map<string, number[]>();
  if (!all) {
    addWords.forEach((bag, ai) => {
      for (const w of bag.counts.keys()) {
        const list = rare.get(w);
        if (!list) rare.set(w, [ai]);
        else if (list.length <= PAIR_RARE_MAX) list.push(ai);
      }
    });
  }
  dels.forEach((d, di) => {
    if (!d.tagName) return;
    const center = dels.length > 1 ? Math.round((di * (adds.length - 1)) / (dels.length - 1)) : 0;
    const lo = all ? 0 : Math.max(0, center - PAIR_WINDOW);
    const hi = all ? adds.length : Math.min(adds.length, center + PAIR_WINDOW + 1);
    const nearby: number[] = [];
    for (let ai = lo; ai < hi; ai++) nearby.push(ai);
    // Rare words shared with each same-kind added block outside the window (other kinds
    // can't pair, so they mustn't take up the PAIR_RARE_TOP slots).
    const shared = new Map<number, number>();
    if (!all) {
      for (const w of delWords[di].counts.keys()) {
        const list = rare.get(w);
        if (!list || list.length > PAIR_RARE_MAX) continue;
        for (const ai of list) {
          if ((ai < lo || ai >= hi) && adds[ai].tagName === d.tagName) shared.set(ai, (shared.get(ai) ?? 0) + 1);
        }
      }
    }
    const far = [...shared]
      .sort((x, y) => y[1] - x[1] || Math.abs(x[0] - center) - Math.abs(y[0] - center) || x[0] - y[0])
      .slice(0, PAIR_RARE_TOP)
      .map(([ai]) => ai);
    for (const ai of [...nearby, ...far]) {
      if (adds[ai].tagName !== d.tagName) continue;
      pairWork.scored++;
      const score = overlap(delWords[di], addWords[ai]);
      // Lists, tables and blockquotes are diffed by part, so any shared content is enough.
      // Short paragraphs with a rewritten phrase share few content words, so a weaker
      // content match also counts when the full text is mostly unchanged.
      const ok = STRUCTURED.has(d.tagName)
        ? score >= STRUCTURED_MIN_OVERLAP
        : score >= PAIR_MIN_OVERLAP
          || (score >= PAIR_WEAK_OVERLAP && sim(di, ai) >= PAIR_WEAK_SIMILARITY);
      if (ok) candidates.push({ di, ai, score, dist: Math.abs(ai - center) });
    }
  });
  candidates.sort((x, y) => y.score - x.score || x.dist - y.dist || x.di - y.di || x.ai - y.ai);

  const pairOf = new Map<number, number>();
  const usedDels = new Set<number>();
  for (const { di, ai } of candidates) {
    if (usedDels.has(di) || pairOf.has(ai)) continue;
    // Lists, tables and blockquotes are diffed by part, so any same-kind match works; other
    // blocks must be similar enough for markInline to mark them.
    if (!STRUCTURED.has(adds[ai].tagName)) {
      if (!addText[ai].trim()) continue;
      if (sim(di, ai) < INLINE_MIN_SIMILARITY) continue;
    }
    pairOf.set(ai, di);
    usedDels.add(di);
  }
  return pairOf;
}

/**
 * Mutate `newRoot` (hast for `newSrc`) so it shows the changes from `oldRoot`
 * (hast for `oldSrc`).
 */
/** Sources of the diff being rendered, for nested block diffs reached through list items. */
let sources = { old: '', new: '' };

export function markProseDiff(oldRoot: HNode, newRoot: HNode, oldSrc: string, newSrc: string): ProseDiffStats {
  sources = { old: oldSrc, new: newSrc };
  try {
    return { changes: diffChildren(oldRoot, newRoot, oldSrc, newSrc) };
  } finally {
    sources = { old: '', new: '' };
  }
}

/**
 * Diff the block children of two containers (the document root, or a blockquote),
 * replacing `newParent.children` with the marked result. Returns the change count.
 */
function diffChildren(oldParent: HNode, newParent: HNode, oldSrc: string, newSrc: string): number {
  const oldBlocks: HNode[] = oldParent.children.filter((n: HNode) => !isWhitespaceText(n));
  const newBlocks: HNode[] = newParent.children.filter((n: HNode) => !isWhitespaceText(n));
  const ops = diffSequences(
    oldBlocks.map(b => blockKey(b, oldSrc)),
    newBlocks.map(b => blockKey(b, newSrc)),
  );

  const out: HNode[] = [];
  let changes = 0;
  for (let k = 0; k < ops.length;) {
    if (ops[k].type === 'equal') {
      out.push(newBlocks[ops[k].b!]);
      k++;
      continue;
    }
    const dels: HNode[] = [];
    const adds: HNode[] = [];
    while (k < ops.length && ops[k].type !== 'equal') {
      if (ops[k].type === 'delete') dels.push(oldBlocks[ops[k].a!]);
      else adds.push(newBlocks[ops[k].b!]);
      k++;
    }

    const pairOf = pairBlocks(dels, adds); // add index -> del index

    // Each unpaired removed block is shown just before the first edited block whose
    // removed partner came after it, ahead of any insertions leading up to that block.
    const byDel = [...pairOf].map(([ai, di]) => ({ ai, di })).sort((x, y) => x.di - y.di);
    const suffixMinAi = new Array<number>(byDel.length + 1);
    suffixMinAi[byDel.length] = adds.length;
    for (let i = byDel.length - 1; i >= 0; i--) suffixMinAi[i] = Math.min(byDel[i].ai, suffixMinAi[i + 1]);
    const pairedDels = new Set(pairOf.values());
    // runStart[t]: start of the run of unpaired additions that ends just before t.
    const runStart = new Array<number>(adds.length + 1);
    runStart[0] = 0;
    for (let t = 1; t <= adds.length; t++) runStart[t] = pairOf.has(t - 1) ? t : runStart[t - 1];
    const removedBefore = new Map<number, HNode[]>();
    dels.forEach((d, di) => {
      if (pairedDels.has(di) || !isVisibleBlock(d)) return;
      let lo = 0;
      let hi = byDel.length;
      while (lo < hi) {
        const mid = (lo + hi) >> 1;
        if (byDel[mid].di > di) hi = mid;
        else lo = mid + 1;
      }
      const t = runStart[suffixMinAi[lo]];
      const bucket = removedBefore.get(t);
      if (bucket) bucket.push(d);
      else removedBefore.set(t, [d]);
    });
    const emitRemoved = (t: number) => {
      for (const d of removedBefore.get(t) ?? []) {
        out.push(wrapBlock('del', stripIds(d)));
        changes++;
      }
    };

    adds.forEach((a, ai) => {
      emitRemoved(ai);
      const di = pairOf.get(ai);
      if (di === undefined) {
        if (!isVisibleBlock(a)) {
          out.push(a);
          return;
        }
        out.push(wrapBlock('ins', a));
        changes++;
        return;
      }
      const inline =
        a.tagName === 'blockquote' ? nested(() => diffChildren(dels[di], a, oldSrc, newSrc))
        : a.tagName === 'table' ? markTable(dels[di], a)
        : a.tagName === 'ul' || a.tagName === 'ol' ? markList(dels[di], a)
        : markInline(dels[di], a);
      if (inline === null) {
        if (isVisibleBlock(dels[di])) {
          out.push(wrapBlock('del', stripIds(dels[di])));
          changes++;
        }
        if (isVisibleBlock(a)) {
          out.push(wrapBlock('ins', a));
          changes++;
        } else {
          out.push(a);
        }
      } else if (inline === 0 && codeText(dels[di]) === codeText(a)
        && sameIgnoringSpace(blockKey(dels[di], oldSrc), blockKey(a, newSrc))) {
        // Only line wrapping or spacing changed in prose (spacing in code is meaningful).
        out.push(a);
      } else if (inline === 0) {
        // Same words, different Markdown (emphasis, link target, code span, ...).
        out.push(wrapBlock('ins', a, 'diff-format'));
        changes++;
      } else if (a.tagName === 'pre' && codeSpacingChanged(dels[di], a)) {
        // Word marks can't show a re-indented code line (spacing in code is meaningful).
        out.push(wrapBlock('ins', a, 'diff-format'));
        changes += inline + 1;
      } else {
        out.push(a);
        changes += inline;
      }
    });
    emitRemoved(adds.length);
  }

  newParent.children = out.flatMap((n, i) => (i === 0 ? [n] : [{ type: 'text', value: '\n' }, n]));
  return changes;
}

const toHast = unified()
  .use(remarkParse)
  .use(remarkFrontmatter, ['yaml', 'toml'])
  .use(remarkGfm)
  .use(remarkRehype, { allowDangerousHtml: true })
  .use(rehypeRaw)
  .use(rehypeSlug);

// No heading permalinks: in Compare they'd set a hash for a view that isn't mounted.
// Compare wraps tables in a focusable scroller like the document view; suggestion
// previews don't, so a review card adds no tab stops.
function finisher(base: LinkBase, scrollTables = false) {
  const p = unified()
    .use(rewriteRelativeUrls(base))
    .use(rehypeSanitize, diffSanitizeSchema)
    // After sanitizing, so direction follows only the content that is rendered.
    .use(addDirAuto);
  if (scrollTables) p.use(wrapTables);
  return p.use(rehypeStringify);
}

function parse(md: string): { hast: HNode; frontmatter: string | null } {
  const mdast = toHast.parse(md) as HNode;
  const first = mdast.children?.[0];
  const frontmatter = first && (first.type === 'yaml' || first.type === 'toml') ? `${first.type}\n${String(first.value ?? '')}` : null;
  const hast = toHast.runSync(mdast) as HNode;
  stripDiffClasses(hast);
  return { hast, frontmatter };
}

/**
 * Remove author-written `diff-*` classes (raw HTML like `<del class="diff-block">`),
 * so only the markers this module adds look like changes.
 */
function stripDiffClasses(node: HNode) {
  const cls = node.properties?.className;
  if (Array.isArray(cls)) {
    const kept = cls.filter((c: unknown) => !(typeof c === 'string' && c.startsWith('diff-')));
    if (kept.length !== cls.length) node.properties.className = kept;
  }
  node.children?.forEach(stripDiffClasses);
}

export interface ProseDiffResult {
  html: string;
  changes: number;
  frontmatterChanged: boolean;
}

/**
 * Render `newMd` as sanitized HTML with the changes from `oldMd` marked inline, or
 * null when either side nests too deeply (see MAX_NESTING).
 */
export function renderProseDiff(oldMd: string, newMd: string, base: LinkBase = ''): ProseDiffResult | null {
  if (nestingTooDeep(oldMd) || nestingTooDeep(newMd)) return null;
  const before = parse(oldMd);
  const after = parse(newMd);
  const { changes } = markProseDiff(before.hast, after.hast, oldMd, newMd);
  const fin = finisher(base, true);
  const html = fin.stringify(fin.runSync(after.hast) as HNode) as string;
  return { html, changes, frontmatterChanged: before.frontmatter !== after.frontmatter };
}

/**
 * Make rendered passage HTML safe to show outside the document: ids are dropped
 * (they would duplicate the document's), headings become styled blocks, and links
 * become plain styled text,
 * so a preview never navigates away or steals a click meant for its card.
 */
function inertTree(node: HNode) {
  if (node.type === 'element') {
    if (node.properties) delete node.properties.id;
    // Remote images aren't fetched: a suggestion's text is anyone's with suggest
    // access, and loading its images would tell them who viewed it and when. The
    // image shows as a placeholder with its alt text and, on hover, its URL. The
    // document's own (relative) images still load.
    if (node.tagName === 'img' && isRemote(node.properties?.src)) {
      const alt = typeof node.properties.alt === 'string' ? node.properties.alt.trim() : '';
      node.tagName = 'span';
      node.properties = { className: ['preview-image'], title: String(node.properties.src) };
      node.children = [{ type: 'text', value: alt ? `[image: ${alt}]` : '[image]' }];
      return;
    }
    if (node.tagName === 'a') {
      // The destination stays inspectable on hover. It has passed the sanitizer.
      const href = node.properties?.href;
      node.tagName = 'span';
      node.properties = { className: ['preview-link'], ...(typeof href === 'string' && href ? { title: href } : {}) };
    }
    // Headings in a passage would join the page's outline.
    const level = /^h([1-6])$/.exec(node.tagName);
    if (level) {
      const dir = node.properties?.dir;
      node.tagName = 'div';
      node.properties = { className: ['preview-heading', `preview-h${level[1]}`], ...(dir ? { dir } : {}) };
    }
  }
  // <picture> sources are srcsets the preview doesn't vet; its <img> fallback stays.
  if (node.children) node.children = node.children.filter((c: HNode) => !(c.type === 'element' && c.tagName === 'source'));
  node.children?.forEach(inertTree);
}

/** Stands in for this server when resolving a src; `.invalid` never resolves. */
const LOCAL = 'http://verso.invalid/d/doc/';

/**
 * A src fetched from somewhere other than this server. Resolved with the URL parser,
 * as the browser would, so spellings it normalizes (`\\host/x`, `/\host`, tabs or
 * newlines inside `//`, mixed-case schemes) can't pass for relative. Anything that
 * doesn't parse counts as remote.
 */
function isRemote(src: unknown): boolean {
  if (typeof src !== 'string') return false;
  try {
    const url = new URL(src, LOCAL);
    return url.protocol !== 'http:' || url.host !== 'verso.invalid';
  } catch {
    return true;
  }
}

// One finisher per base: every review card renders two or three passages.
const inertFinishers = new Map<string, ReturnType<typeof finisher>>();

function stringifyInert(hast: HNode, base: LinkBase): string {
  const key = JSON.stringify(base);
  let fin = inertFinishers.get(key);
  if (!fin) inertFinishers.set(key, (fin = finisher(base)));
  const tree = fin.runSync(hast) as HNode;
  inertTree(tree);
  return fin.stringify(tree) as string;
}

/** Render a Markdown passage (a suggestion's text) for a preview; see `inertTree`. */
export function renderPassage(md: string, base: LinkBase = ''): string {
  return stringifyInert(parse(md).hast, base);
}

/** `renderProseDiff` for a preview passage: the same marks, made inert like `renderPassage`. */
export function renderPassageDiff(oldMd: string, newMd: string, base: LinkBase = ''): ProseDiffResult | null {
  if (nestingTooDeep(oldMd) || nestingTooDeep(newMd)) return null;
  const before = parse(oldMd);
  const after = parse(newMd);
  const { changes } = markProseDiff(before.hast, after.hast, oldMd, newMd);
  return { html: stringifyInert(after.hast, base), changes, frontmatterChanged: before.frontmatter !== after.frontmatter };
}
