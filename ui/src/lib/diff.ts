// In-house diff primitives: an LCS sequence diff, a word-level text diff built on it,
// and the line diff used by the Compare view's source mode.

export type DiffOpType = 'equal' | 'insert' | 'delete';

export interface DiffOp {
  type: DiffOpType;
  /** The text; for equal ops, as it appears in the new string. */
  text: string;
  /** Equal ops only: the old string's text, when it differs in whitespace. */
  old?: string;
}

export interface SeqOp {
  type: DiffOpType;
  /** Index into `a` (for equal/delete). */
  a?: number;
  /** Index into `b` (for equal/insert). */
  b?: number;
}

/**
 * Above this many LCS table cells a range is split on lines (or tokens) that occur
 * exactly once on each side, patience-diff style, and each gap is diffed on its own.
 * A gap that is still too large and has no such anchors is reported as one delete +
 * insert. Keeps memory bounded (~16 MB per table) on large or pathological inputs.
 */
export const MAX_LCS_CELLS = 4_000_000;

/**
 * Diff two sequences by longest common subsequence. Within each run of changes,
 * deletions are emitted before insertions.
 */
export function diffSequences(a: readonly string[], b: readonly string[]): SeqOp[] {
  const ops: SeqOp[] = [];
  diffRange(a, b, 0, a.length, 0, b.length, ops);
  return ops;
}

function diffRange(a: readonly string[], b: readonly string[], aLo: number, aHi: number, bLo: number, bHi: number, ops: SeqOp[]) {
  while (aLo < aHi && bLo < bHi && a[aLo] === b[bLo]) ops.push({ type: 'equal', a: aLo++, b: bLo++ });
  let suffix = 0;
  while (aHi - suffix > aLo && bHi - suffix > bLo && a[aHi - suffix - 1] === b[bHi - suffix - 1]) suffix++;
  aHi -= suffix;
  bHi -= suffix;

  const m = aHi - aLo;
  const n = bHi - bLo;
  if (m === 0 || n === 0 || (m + 1) * (n + 1) <= MAX_LCS_CELLS) {
    lcsRange(a, b, aLo, aHi, bLo, bHi, ops);
  } else {
    const anchors = uniqueAnchors(a, b, aLo, aHi, bLo, bHi);
    if (anchors.length === 0) {
      for (let i = aLo; i < aHi; i++) ops.push({ type: 'delete', a: i });
      for (let j = bLo; j < bHi; j++) ops.push({ type: 'insert', b: j });
    } else {
      let i = aLo;
      let j = bLo;
      for (const [ai, bj] of anchors) {
        diffRange(a, b, i, ai, j, bj, ops);
        ops.push({ type: 'equal', a: ai, b: bj });
        i = ai + 1;
        j = bj + 1;
      }
      diffRange(a, b, i, aHi, j, bHi, ops);
    }
  }

  for (let k = 0; k < suffix; k++) ops.push({ type: 'equal', a: aHi + k, b: bHi + k });
}

/**
 * Elements occurring exactly once in each range, as (aIndex, bIndex) pairs, reduced
 * to the longest run that is increasing on both sides.
 */
function uniqueAnchors(a: readonly string[], b: readonly string[], aLo: number, aHi: number, bLo: number, bHi: number): [number, number][] {
  const countA = new Map<string, number>();
  for (let i = aLo; i < aHi; i++) countA.set(a[i], countA.has(a[i]) ? -1 : i);
  const countB = new Map<string, number>();
  for (let j = bLo; j < bHi; j++) countB.set(b[j], countB.has(b[j]) ? -1 : j);
  const pairs: [number, number][] = [];
  for (let i = aLo; i < aHi; i++) {
    const j = countB.get(a[i]);
    if (countA.get(a[i]) === i && j !== undefined && j >= 0) pairs.push([i, j]);
  }
  // Longest increasing subsequence on b index (pairs are already sorted by a index).
  const tails: number[] = [];
  const prev: number[] = new Array(pairs.length);
  for (let k = 0; k < pairs.length; k++) {
    let lo = 0;
    let hi = tails.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (pairs[tails[mid]][1] < pairs[k][1]) lo = mid + 1;
      else hi = mid;
    }
    prev[k] = lo > 0 ? tails[lo - 1] : -1;
    tails[lo] = k;
  }
  const out: [number, number][] = [];
  for (let k = tails.length ? tails[tails.length - 1] : -1; k >= 0; k = prev[k]) out.push(pairs[k]);
  return out.reverse();
}

function lcsRange(a: readonly string[], b: readonly string[], aLo: number, aHi: number, bLo: number, bHi: number, ops: SeqOp[]) {
  const m = aHi - aLo;
  const n = bHi - bLo;
  // dp[i][j] = LCS length of a[aLo+i..aHi) and b[bLo+j..bHi) (suffix form, so the
  // forward walk below can emit ops in order without reversing).
  const w = n + 1;
  const dp = new Uint32Array((m + 1) * w);
  for (let i = m - 1; i >= 0; i--) {
    for (let j = n - 1; j >= 0; j--) {
      dp[i * w + j] = a[aLo + i] === b[bLo + j]
        ? dp[(i + 1) * w + j + 1] + 1
        : Math.max(dp[(i + 1) * w + j], dp[i * w + j + 1]);
    }
  }
  let i = 0;
  let j = 0;
  const dels: SeqOp[] = [];
  const ins: SeqOp[] = [];
  const flush = () => {
    for (const op of dels) ops.push(op);
    for (const op of ins) ops.push(op);
    dels.length = 0;
    ins.length = 0;
  };
  while (i < m || j < n) {
    if (i < m && j < n && a[aLo + i] === b[bLo + j]) {
      flush();
      ops.push({ type: 'equal', a: aLo + i, b: bLo + j });
      i++;
      j++;
    } else if (j < n && (i === m || dp[i * w + j + 1] >= dp[(i + 1) * w + j])) {
      ins.push({ type: 'insert', b: bLo + j });
      j++;
    } else {
      dels.push({ type: 'delete', a: aLo + i });
      i++;
    }
  }
  flush();
}

const wordSegmenter: Intl.Segmenter | null =
  typeof Intl !== 'undefined' && 'Segmenter' in Intl ? new Intl.Segmenter('en', { granularity: 'word' }) : null;

/**
 * Split text into word, whitespace, and punctuation tokens. Uses Intl.Segmenter so
 * CJK text splits into words, and emoji and combining marks stay whole. Joining the
 * tokens returns the input unchanged.
 */
export function tokenize(text: string): string[] {
  if (!text) return [];
  if (wordSegmenter) {
    const out: string[] = [];
    for (const { segment } of wordSegmenter.segment(text)) {
      // Segmenter emits each whitespace char separately; merge runs so "a  b" → "a", "  ", "b".
      const last = out.length - 1;
      if (last >= 0 && isWhitespace(segment) && isWhitespace(out[last])) out[last] += segment;
      else out.push(segment);
    }
    return out;
  }
  return text.match(/[\p{L}\p{N}\p{M}_'’]+|\s+|[^\p{L}\p{N}\p{M}_\s]/gu) ?? [];
}

function isWhitespace(s: string): boolean {
  return /^\s+$/.test(s);
}

/**
 * Word-level diff of two strings. Concatenating the equal+delete ops yields `a`;
 * concatenating the equal+insert ops yields `b`. Adjacent ops of one type are
 * merged, and whitespace that only separates two changes is folded into them so a
 * rewritten phrase reads as one deletion followed by one insertion.
 */
export function wordDiff(a: string, b: string, opts: { phrases?: boolean } = {}): DiffOp[] {
  const ta = tokenize(a);
  const tb = tokenize(b);
  // Any whitespace run matches any other, so reflowed lines don't read as edits.
  const key = (t: string) => (isWhitespace(t) ? ' ' : t);
  const raw: DiffOp[] = diffSequences(ta.map(key), tb.map(key)).map(op => {
    if (op.type === 'insert') return { type: op.type, text: tb[op.b!] };
    if (op.type === 'delete') return { type: op.type, text: ta[op.a!] };
    const text = tb[op.b!];
    const old = ta[op.a!];
    return old === text ? { type: op.type, text } : { type: op.type, text, old };
  });

  // Fold whitespace-only equal tokens sandwiched between changes into both sides.
  const folded: DiffOp[] = [];
  for (let k = 0; k < raw.length; k++) {
    const op = raw[k];
    if (op.type === 'equal' && isWhitespace(op.text) && k > 0 && k < raw.length - 1
      && raw[k - 1].type !== 'equal' && raw[k + 1].type !== 'equal') {
      folded.push({ type: 'delete', text: op.old ?? op.text }, { type: 'insert', text: op.text });
    } else {
      folded.push(op);
    }
  }

  if (opts.phrases) absorbShortEqualities(folded);

  // Within each run of changes, put all deletions before all insertions, then merge.
  const out: DiffOp[] = [];
  let del = '';
  let ins = '';
  const flush = () => {
    if (del) pushMerged(out, 'delete', del);
    if (ins) pushMerged(out, 'insert', ins);
    del = '';
    ins = '';
  };
  for (const op of folded) {
    if (op.type === 'delete') del += op.text;
    else if (op.type === 'insert') ins += op.text;
    else {
      flush();
      pushMerged(out, 'equal', op.text, op.old);
    }
  }
  flush();
  return out;
}

/** Control (other than whitespace) and private-use characters (see absorbShortEqualities). */
const STRUCTURAL = /(?!\s)[\p{Cc}\p{Co}]/u;

/** Characters that aren't whitespace. */
const visibleLength = (s: string) => s.replace(/\s+/g, '').length;

/**
 * Turn an unchanged stretch between two changes into part of them when it is no
 * longer than the larger side of each neighbouring change, so a rewritten phrase reads as one
 * deletion and one insertion instead of interleaved fragments. "comments, and
 * suggestions." -> "comments, suggestions, and merges." marks "and suggestions" as
 * replaced by "suggestions, and merges", not "suggestions, and ~~suggestions~~ merges".
 * Each stretch is weighed against its neighbours as the word diff found them, not
 * as grown by absorbing, so one absorption never makes a longer stretch absorbable.
 * Several short ones can still join up: where every other word changes ("the cat
 * sat on the mat" -> "a cat lay on my mat"), the run reads as one replacement, as
 * with diff-match-patch's semantic cleanup. That is intended; see the tests.
 * Works on per-token ops in place; each side's text is unchanged. Stretches holding
 * control or private-use characters (the prose diff's separators and placeholders
 * for nested blocks, images and entities) stay: they align structure, not words.
 */
function absorbShortEqualities(ops: DiffOp[]) {
  // Runs of consecutive ops of one kind (equal vs change), as [start, end) ranges.
  const runs: { equal: boolean; start: number; end: number }[] = [];
  for (let k = 0; k < ops.length; k++) {
    const equal = ops[k].type === 'equal';
    const last = runs[runs.length - 1];
    if (last && last.equal === equal) last.end = k + 1;
    else runs.push({ equal, start: k, end: k + 1 });
  }
  const size = (r: { start: number; end: number }) => {
    let del = 0;
    let ins = 0;
    for (let k = r.start; k < r.end; k++) {
      const n = visibleLength(ops[k].text);
      if (ops[k].type === 'delete') del += n;
      else ins += n;
    }
    return Math.max(del, ins);
  };
  const absorb = new Set<number>();
  for (let r = 1; r < runs.length - 1; r++) {
    const run = runs[r];
    if (!run.equal) continue;
    let len = 0;
    let structural = false;
    for (let k = run.start; k < run.end; k++) {
      len += visibleLength(ops[k].text);
      if (STRUCTURAL.test(ops[k].text) || (ops[k].old !== undefined && STRUCTURAL.test(ops[k].old!))) structural = true;
    }
    if (!structural && len <= size(runs[r - 1]) && len <= size(runs[r + 1])) absorb.add(r);
  }
  if (absorb.size === 0) return;
  const out: DiffOp[] = [];
  runs.forEach((run, r) => {
    for (let k = run.start; k < run.end; k++) {
      const op = ops[k];
      if (absorb.has(r)) out.push({ type: 'delete', text: op.old ?? op.text }, { type: 'insert', text: op.text });
      else out.push(op);
    }
  });
  // Refilled one by one: spreading a long paragraph's ops into splice() can
  // pass the engine's argument limit.
  ops.length = 0;
  for (const op of out) ops.push(op);
}

export function pushMerged(out: DiffOp[], type: DiffOpType, text: string, old?: string) {
  const last = out[out.length - 1];
  if (last && last.type === type) {
    if (old !== undefined || last.old !== undefined) last.old = (last.old ?? last.text) + (old ?? text);
    last.text += text;
  } else if (old !== undefined && old !== text) {
    out.push({ type, text, old });
  } else {
    out.push({ type, text });
  }
}

/** The old-side view of a diff: equal ops carry the old text. */
function oldSide(ops: DiffOp[]): DiffOp[] {
  return ops.filter(o => o.type !== 'insert').map(o => (o.old !== undefined ? { type: o.type, text: o.old } : o));
}

/** Share of non-whitespace characters, across both sides, that are unchanged. */
export function similarity(ops: DiffOp[]): number {
  let same = 0;
  let total = 0;
  for (const op of ops) {
    const len = op.text.replace(/\s+/g, '').length;
    if (op.type === 'equal') {
      same += 2 * len;
      total += 2 * len;
    } else {
      total += len;
    }
  }
  return total === 0 ? 1 : same / total;
}

// --- Line diff (source view) ---

export interface DiffLine {
  type: 'added' | 'removed' | 'context' | 'separator';
  text: string;
  /**
   * Word-level marks for a changed line paired with its counterpart in the same hunk.
   * Removed lines carry equal+delete ops; added lines carry equal+insert ops.
   */
  segments?: DiffOp[];
}

const LINE_CONTEXT = 3;
/** Pair a removed and an added line for word marking only when they are this similar. */
const LINE_PAIR_MIN_SIMILARITY = 0.4;

/** Line diff with 3 lines of context and collapsed unchanged runs. */
export function lineDiff(a: string, b: string): DiffLine[] {
  const linesA = a.split('\n');
  const linesB = b.split('\n');
  const ops = diffSequences(linesA, linesB);

  // Word-level segments for changed lines, paired in order within each hunk.
  const segments = new Map<number, DiffOp[]>();
  for (let k = 0; k < ops.length;) {
    if (ops[k].type === 'equal') { k++; continue; }
    const dels: number[] = [];
    const adds: number[] = [];
    while (k < ops.length && ops[k].type !== 'equal') {
      (ops[k].type === 'delete' ? dels : adds).push(k);
      k++;
    }
    for (let p = 0; p < Math.min(dels.length, adds.length); p++) {
      const words = wordDiff(linesA[ops[dels[p]].a!], linesB[ops[adds[p]].b!]);
      if (similarity(words) < LINE_PAIR_MIN_SIMILARITY) continue;
      segments.set(dels[p], trimMarks(oldSide(words)));
      segments.set(adds[p], trimMarks(words.filter(w => w.type !== 'delete').map(w => ({ type: w.type, text: w.text }))));
    }
  }

  const result: DiffLine[] = [];
  let hidden = 0;
  const flushHidden = () => {
    if (hidden > 0) {
      result.push({ type: 'separator', text: `··· ${hidden} unchanged line${hidden === 1 ? '' : 's'} ···` });
      hidden = 0;
    }
  };
  for (let k = 0; k < ops.length; k++) {
    const op = ops[k];
    if (op.type === 'equal') {
      let near = false;
      for (let d = Math.max(0, k - LINE_CONTEXT); d <= Math.min(ops.length - 1, k + LINE_CONTEXT); d++) {
        if (ops[d].type !== 'equal') { near = true; break; }
      }
      if (near) {
        flushHidden();
        result.push({ type: 'context', text: ' ' + linesA[op.a!] });
      } else {
        hidden++;
      }
    } else {
      flushHidden();
      const added = op.type === 'insert';
      const line: DiffLine = {
        type: added ? 'added' : 'removed',
        text: (added ? '+' : '-') + (added ? linesB[op.b!] : linesA[op.a!]),
      };
      const seg = segments.get(k);
      if (seg) line.segments = seg;
      result.push(line);
    }
  }
  flushHidden();
  return result;
}

/**
 * For display: move leading/trailing whitespace of each insert/delete out of the
 * marked span, so underlines and strikethroughs cover words, not the spaces around them.
 */
export function trimMarks(ops: DiffOp[]): DiffOp[] {
  const out: DiffOp[] = [];
  for (const op of ops) {
    if (op.type === 'equal') {
      pushMerged(out, 'equal', op.text);
      continue;
    }
    const text = op.text;
    let lo = 0;
    let hi = text.length;
    while (lo < hi && /\s/.test(text[lo])) lo++;
    while (hi > lo && /\s/.test(text[hi - 1])) hi--;
    if (lo > 0) pushMerged(out, 'equal', text.slice(0, lo));
    if (hi > lo) out.push({ type: op.type, text: text.slice(lo, hi) });
    if (hi < text.length) pushMerged(out, 'equal', text.slice(hi));
  }
  return out;
}
