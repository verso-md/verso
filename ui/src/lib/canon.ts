// The canonical form of a document's text, which is what revisions hold and what
// accepting a suggestion works on. Must match `crates/verso-core/src/canon.rs`.

const WHITE_SPACE = /\p{White_Space}/u;

/** `line` without whitespace at its end, as Rust's `trim_end` (`trimEnd` also drops U+FEFF). */
function trimEnd(line: string): string {
  let end = line.length;
  while (end > 0 && WHITE_SPACE.test(line[end - 1])) end--;
  return line.slice(0, end);
}

/** `content` in canonical form (spec §3). */
export function canonicalize(content: string): string {
  const lines = content.replace(/^\uFEFF+/, '').replace(/\r\n?/g, '\n').split('\n')
    // Two spaces at the end of a line are a hard line break.
    .map(line => (line.endsWith('  ') ? `${trimEnd(line)}  ` : trimEnd(line)));
  while (lines.length > 1 && lines[lines.length - 1] === '') lines.pop();
  return `${lines.join('\n')}\n`.replace(/\n{4,}/g, '\n\n\n').normalize('NFC');
}

/** Where each line of `content` starts, there and in its canonical form. */
interface LineMap {
  content: string;
  starts: number[];
  canonicalStarts: number[];
}

// Every card in the review panel asks about the same document.
let lineMap: LineMap | null = null;

function lineMapOf(content: string): LineMap {
  if (lineMap?.content === content) return lineMap;
  const starts: number[] = [];
  const canonicalStarts: number[] = [];
  let start = /^\uFEFF*/.exec(content)![0].length;
  let canonicalStart = 0;
  let lineEnds = 0;
  for (const line of content.slice(start).split(/(?<=\r\n|\r(?!\n)|\n)/)) {
    starts.push(start);
    canonicalStarts.push(canonicalStart);
    const text = line.replace(/[\r\n]+$/, '');
    const kept = text.endsWith('  ') ? `${trimEnd(text)}  ` : trimEnd(text);
    // More than two blank lines in a row become two.
    lineEnds = kept ? 1 : lineEnds + 1;
    canonicalStart += kept.normalize('NFC').length + (lineEnds <= 3 ? 1 : 0);
    start += line.length;
  }
  if (/[\r\n]$/.test(content)) {
    starts.push(start);
    canonicalStarts.push(canonicalStart);
  }
  lineMap = { content, starts, canonicalStarts };
  return lineMap;
}

/** The last of the ascending `starts` that is at or before `at`. */
function lineAt(starts: number[], at: number): number {
  let low = 0;
  for (let high = starts.length; high - low > 1;) {
    const middle = (low + high) >> 1;
    if (starts[middle] <= at) low = middle;
    else high = middle;
  }
  return low;
}

/** Where offset `at` of `content` is in `canonical`. Null if what is before it on its line changes there. */
function canonicalOffset({ content, starts, canonicalStarts }: LineMap, canonical: string, at: number): number | null {
  const line = lineAt(starts, at);
  // Between the \r and the \n of a line ending counts as after it.
  const before = content.slice(starts[line], at);
  if (before.endsWith('\r')) return canonicalStarts[line + 1] ?? null;
  const composed = before.normalize('NFC');
  const start = canonicalStarts[line];
  return canonical.startsWith(composed, start) ? start + composed.length : null;
}

/**
 * Where [start, end) of `content` is in `canonical`, its canonical form. Null if it
 * begins or ends within what canonicalization changes, such as a decomposed `é`.
 */
export function canonicalSpan(
  content: string,
  canonical: string,
  { start, end }: { start: number; end: number },
): { start: number; end: number } | null {
  if (content === canonical) return { start, end };
  const map = lineMapOf(content);
  const from = canonicalOffset(map, canonical, start);
  const to = canonicalOffset(map, canonical, end);
  return from !== null && to !== null && from < to && to <= canonical.length ? { start: from, end: to } : null;
}

// A character and what can compose or reorder with it: combining marks, and the
// letters that Hangul and Kirat Rai compose. Parts split here normalize on their own.
const CLUSTER = /[\s\S][\p{M}\u1160-\u11FF\u{16D67}]*/gu;

/**
 * Where offset `at` of the canonical form of `content` is in `content`. If no offset
 * there has the same text before it, because combining marks were reordered, the start
 * of that character and its marks, or their end if `isEnd`.
 */
function fileOffset({ content, starts, canonicalStarts }: LineMap, at: number, isEnd: boolean): number {
  const line = lineAt(canonicalStarts, at);
  const text = content.slice(starts[line], starts[line + 1]).replace(/[\r\n]+$/, '');
  let column = at - canonicalStarts[line];
  if (text.normalize('NFC') === text) return starts[line] + Math.min(column, text.length);
  for (const { 0: cluster, index } of text.matchAll(CLUSTER)) {
    const composed = cluster.normalize('NFC');
    const start = starts[line] + index;
    if (column === 0) return start;
    if (column < composed.length) {
      const before = composed.slice(0, column);
      for (let length = cluster.length - 1; length > 0; length--) {
        if (cluster.slice(0, length).normalize('NFC') === before) return start + length;
      }
      return isEnd ? start + cluster.length : start;
    }
    column -= composed.length;
  }
  return starts[line] + text.length;
}

/** Where [start, end) of `canonical`, the canonical form of `content`, is in `content`. */
export function fileSpan(
  content: string,
  canonical: string,
  { start, end }: { start: number; end: number },
): { start: number; end: number } {
  if (content === canonical) return { start, end };
  const map = lineMapOf(content);
  return { start: fileOffset(map, start, false), end: fileOffset(map, end, true) };
}
