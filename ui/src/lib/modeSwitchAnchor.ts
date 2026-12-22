// Keeping your place when switching between Read and Edit.
//
// Both views place text by source offset: every rendered element carries
// data-source-start/-end (offsets into doc.content), and the editor works in
// the same offsets. Switching captures an offset and how far below the top of
// the scroll container it sat, and the view that mounts next puts that
// offset back at the same height.
//
// The pure helpers take plain boxes so they can be tested without layout;
// the DOM glue is at the bottom.

import { EditorView } from 'codemirror';
import { diffSequences, tokenize } from './diff';

/** A source range and where it sits on screen (any consistent vertical coordinates). */
export interface SourceBox {
  start: number;
  end: number;
  top: number;
  bottom: number;
}

/**
 * A place to restore after a mode switch: an offset into `source`, and how
 * far below the top of the scroll container it was. `source` is the text the
 * view being left showed, so the offset can be carried over to the text the
 * next view shows (they differ while there are unsaved edits). `target`
 * names the view meant to read it, so one left over from another switch is
 * ignored.
 */
export interface ModeSwitchAnchor {
  target: 'edit' | 'read';
  source: string;
  offset: number;
  top: number;
  /** Left from the very top: open the next view at its top too. */
  atTop?: boolean;
  /** Left with the cursor at the very end: open the reading view at its end. */
  atBottom?: boolean;
  /** Captured in Read: the end of the block whose start is `offset`. */
  blockEnd?: number;
  /** Captured in Edit: the cursor. `offset` is the row placed at `top`. */
  head?: number;
  /**
   * Going back to a view left untouched since the switch: the place first
   * captured in it, put back exactly rather than derived again (see
   * ModeSwitchTrips).
   */
  returning?: boolean;
}

/** A view being arrived at or left: which, the text it shows, and its scroll. */
export interface ViewState {
  view: 'edit' | 'read';
  source: string;
  /** How far the view is scrolled: from the top, or (with topLine) past that line's top. */
  scrollTop: number;
  /** The editor's top visible line, which its scrollTop is measured from. */
  topLine?: number;
}

/** Below this, a scroll difference is rounding, not the reader moving. */
const SCROLL_SLACK_PX = 2;

/** Whether `now` shows what `then` did: same view, same text, scrolled the same. */
export function sameViewState(then: ViewState, now: ViewState): boolean {
  return then.view === now.view && then.source === now.source && then.topLine === now.topLine &&
    Math.abs(then.scrollTop - now.scrollTop) <= SCROLL_SLACK_PX;
}

/**
 * Round trips without drift. Each switch derives the next view's place from
 * the last one's, which can't be exact (the views lay text out differently),
 * so re-deriving on every trip would let a small error add up. Instead, the
 * place first captured in each view is kept, and a switch from a view the
 * reader hasn't touched since arriving goes back to that place as it was.
 * Untouched means no input (scrolling, clicking, typing), the same text, and
 * the same scroll position, so a scroll that came without input (a link
 * followed by script, say) counts as moving too.
 */
export class ModeSwitchTrips {
  private kept: { edit: ModeSwitchAnchor | null; read: ModeSwitchAnchor | null } = { edit: null, read: null };
  private arrival: ViewState | null = null;

  /**
   * Leaving the view `state` describes, where `fresh` is the place captured
   * in it now. Returns the anchor to hand to the other view.
   */
  leave(state: ViewState, fresh: ModeSwitchAnchor | null): ModeSwitchAnchor | null {
    const untouched = this.arrival !== null && sameViewState(this.arrival, state);
    this.arrival = null;
    const target = state.view === 'read' ? 'edit' : 'read';
    if (!untouched) {
      // The reader moved here: this view's place is the one captured now, and
      // the other view will open at a place derived from it, not at the one
      // kept for it, which is stale. The next untouched trip keeps that one.
      this.kept[state.view] = fresh;
      this.kept[target] = null;
      return fresh;
    }
    // Untouched: the place kept for this view still holds, keep it.
    if (this.kept[state.view] === null) this.kept[state.view] = fresh;
    const back = this.kept[target];
    return back ? { ...back, target, returning: true } : fresh;
  }

  /** A view was opened at a mode-switch place and now shows `state`. */
  arrive(state: ViewState): void {
    this.arrival = state;
  }

  /** The reader did something (scrolled, clicked, typed): the view is no longer as arrived at. */
  touch(): void {
    this.arrival = null;
  }
}

/** The trips of this page (one document view and one editor at a time). */
export const modeSwitchTrips = new ModeSwitchTrips();

/** Marks the Read/Edit toggle, whose own input doesn't count as touching the view. */
export const MODE_TOGGLE_ATTR = 'data-mode-toggle';

let inputWatched = false;
function watchInput(): void {
  if (inputWatched || typeof window === 'undefined') return;
  inputWatched = true;
  const touch = (e: Event) => {
    if (e.target instanceof Element && e.target.closest(`[${MODE_TOGGLE_ATTR}]`)) return;
    modeSwitchTrips.touch();
  };
  for (const type of ['wheel', 'touchstart', 'pointerdown', 'keydown']) {
    window.addEventListener(type, touch, { capture: true, passive: true });
  }
}

/** Block elements considered for the top visible block (Read → Edit). */
export const BLOCK_SELECTOR = [
  'p', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'li', 'pre', 'tr', 'hr', 'table',
  'blockquote', 'ul', 'ol', 'dl', 'dt', 'dd', 'details', 'summary', 'figure',
  // A rendered mermaid fence; it keeps its <pre>'s source range.
  'div.mermaid-diagram',
].map(tag => `${tag}[data-source-start][data-source-end]`).join(', ');

/**
 * Deeper of two boxes that both hold a point: later start, then the narrower
 * range. On a full tie (a list with one item) `b`, the later in document
 * order, which is the descendant.
 */
function deeper<T extends { start: number; end: number }>(a: T, b: T): T {
  if (b.start !== a.start) return b.start > a.start ? b : a;
  return b.end <= a.end ? b : a;
}

/**
 * The block at the top of the view whose top edge is at `edge`. Of blocks
 * straddling the edge, the deepest (a `li`, not its `ul`); otherwise the
 * first block below it. Null when every block is above the edge.
 */
export function pickTopBlock<T extends SourceBox>(blocks: readonly T[], edge: number): T | null {
  let straddling: T | null = null;
  let below: T | null = null;
  for (const b of blocks) {
    if (b.top <= edge && b.bottom > edge) {
      straddling = straddling ? deeper(straddling, b) : b;
    } else if (b.top > edge) {
      if (!below || b.top < below.top || (b.top === below.top && deeper(below, b) === b)) below = b;
    }
  }
  return straddling ?? below;
}

/** `offset` clamped to a position in `text`. */
export function clampOffset(text: string, offset: number): number {
  if (!Number.isFinite(offset)) return 0;
  return Math.max(0, Math.min(Math.floor(offset), text.length));
}

/** Start of the line in `text` holding `offset` (clamped into range). */
export function lineStartAt(text: string, offset: number): number {
  const pos = clampOffset(text, offset);
  return pos === 0 ? 0 : text.lastIndexOf('\n', pos - 1) + 1;
}

/**
 * `offset` past any indentation and blockquote markers at it. A nested list
 * item or quoted paragraph starts after them, so an offset at the start of
 * its line would otherwise land in the enclosing list or quote.
 */
export function skipLinePrefix(text: string, offset: number): number {
  let pos = clampOffset(text, offset);
  while (pos < text.length && (text[pos] === ' ' || text[pos] === '\t' || text[pos] === '>')) pos++;
  return pos;
}

/**
 * `offset` carried across one edit: text before or after it keeps its place;
 * an offset inside it is clamped into the replacement.
 */
function mapThroughEdit(from: string, to: string, pos: number): number {
  if (from === to) return pos;
  const max = Math.min(from.length, to.length);
  let prefix = 0;
  while (prefix < max && from.charCodeAt(prefix) === to.charCodeAt(prefix)) prefix++;
  let suffix = 0;
  while (
    suffix < max - prefix &&
    from.charCodeAt(from.length - 1 - suffix) === to.charCodeAt(to.length - 1 - suffix)
  ) suffix++;
  if (pos <= prefix) return pos;
  if (pos >= from.length - suffix) return pos + to.length - from.length;
  return Math.min(pos, to.length - suffix);
}

/**
 * `pos` in the concatenation of `a` carried over to the concatenation of
 * `b`, diffing the two unit by unit (lines, or words). Units equal by `key`
 * map through `inEqual`; a run of changed units is one hunk, mapped through
 * `inHunk` with offsets local to it.
 */
function mapThroughUnits(
  a: readonly string[],
  b: readonly string[],
  key: (unit: string) => string,
  pos: number,
  inEqual: (from: string, to: string, local: number) => number,
  inHunk: (from: string, to: string, local: number) => number,
): number {
  const ops = diffSequences(a.map(key), b.map(key));
  let i = 0;
  let j = 0;
  let aOff = 0;
  let bOff = 0;
  for (let k = 0; k < ops.length; ) {
    if (ops[k].type === 'equal') {
      const end = aOff + a[i].length;
      if (pos < end || (i === a.length - 1 && pos === end)) return bOff + inEqual(a[i], b[j], pos - aOff);
      aOff = end;
      bOff += b[j].length;
      i++;
      j++;
      k++;
      continue;
    }
    // A hunk: the run of deletes and inserts up to the next equal unit.
    const hunkA = aOff;
    const hunkB = bOff;
    let fromText = '';
    let toText = '';
    while (k < ops.length && ops[k].type !== 'equal') {
      if (ops[k].type === 'delete') fromText += a[i++];
      else toText += b[j++];
      k++;
    }
    aOff += fromText.length;
    bOff += toText.length;
    if (pos >= hunkA && (pos < aOff || (i === a.length && pos === aOff))) {
      return hunkB + inHunk(fromText, toText, pos - hunkA);
    }
  }
  return Math.min(pos, bOff);
}

/** `text` split into lines, each keeping its line break, so they join back to `text`. */
function splitLines(text: string): string[] {
  const lines = text.split('\n');
  return lines.map((line, i) => (i < lines.length - 1 ? line + '\n' : line));
}

/** A line without its line break, so CRLF and LF lines compare equal. */
function lineKey(line: string): string {
  return line.replace(/\r?\n$/, '').replace(/\r$/, '');
}

/** A column carried to an equal line, which may end in a different line break. */
function mapInLine(from: string, to: string, local: number): number {
  const fromText = lineKey(from).length;
  const toText = lineKey(to).length;
  if (local <= fromText) return Math.min(local, toText);
  // On the line break: the same place in the other one.
  return Math.max(toText, to.length - (from.length - local));
}

/** Words map like lines, CRLF and LF whitespace alike. */
function wordKey(word: string): string {
  return word.replace(/\r\n/g, '\n');
}

/**
 * An offset carried to an equal word (equal once CRLF is read as LF): a
 * whitespace one can hold line breaks anywhere, followed by indentation, so
 * the two are walked side by side with each CRLF matched to an LF.
 */
function mapInWord(from: string, to: string, local: number): number {
  let i = 0;
  let j = 0;
  while (i < local && j < to.length) {
    if (from[i] === '\r' && from[i + 1] === '\n' && to[j] === '\n') {
      // On the \n of a CRLF: the LF it matches.
      if (local === i + 1) return j;
      i += 2;
      j += 1;
    } else if (to[j] === '\r' && to[j + 1] === '\n' && from[i] === '\n') {
      i += 1;
      j += 2;
    } else {
      i++;
      j++;
    }
  }
  return Math.min(j, to.length);
}

/** An offset in a changed run of lines, carried through its words. */
function mapInChangedLines(from: string, to: string, local: number): number {
  return mapThroughUnits(tokenize(from), tokenize(to), wordKey, local, mapInWord, mapThroughEdit);
}

/**
 * Carry `offset` from `from` over to `to`, an edited copy of it. The two are
 * diffed by line, so each edit is its own hunk: an offset on an unchanged
 * line keeps its place on that line, however many edits are above or below
 * it. Within a changed run of lines they are diffed again by word, so text
 * left alone between two edits on one line keeps its place too. Lines that
 * differ only in their line break (CRLF in the file, LF in the editor) are
 * unchanged.
 */
export function mapOffset(from: string, to: string, offset: number): number {
  const pos = clampOffset(from, offset);
  if (from === to) return pos;
  return clampOffset(to, mapThroughUnits(splitLines(from), splitLines(to), lineKey, pos, mapInLine, mapInChangedLines));
}

/**
 * The element to show for source `offset`: the deepest one whose range holds
 * it, else the nearest one starting after it (the offset is between blocks),
 * else the one ending last (the offset is past every element).
 *
 * A range holds its end offset too: a cursor at the end of a line sits just
 * past the last character of the block on it, and belongs to that block.
 * Where one element ends as the next starts, the later start wins.
 */
export function elementForOffset<T extends { start: number; end: number }>(
  elements: readonly T[],
  offset: number,
): T | null {
  let containing: T | null = null;
  let following: T | null = null;
  let last: T | null = null;
  for (const e of elements) {
    if (e.start <= offset && offset <= e.end) {
      containing = containing ? deeper(containing, e) : e;
    } else if (e.start > offset) {
      if (!following || e.start < following.start || (e.start === following.start && e.end > following.end)) following = e;
    }
    if (!last || e.end > last.end || (e.end === last.end && e.start < last.start)) last = e;
  }
  return containing ?? following ?? last;
}

/**
 * Roughly the top of the line in `box` where source `offset` is drawn: as
 * far down the box as the offset is through its range, from the first line's
 * top (the range's start) to the last line's (its end). Close for wrapped
 * prose and code, where text runs evenly.
 */
export function offsetTop(box: SourceBox, offset: number, lineHeight = 0): number {
  const span = box.end - box.start;
  if (span <= 0) return box.top;
  const fraction = Math.max(0, Math.min(1, (offset - box.start) / span));
  return box.top + fraction * Math.max(0, box.bottom - box.top - lineHeight);
}

// ── DOM glue ────────────────────────────────────────────────────────────────

interface ElementBox extends SourceBox {
  el: HTMLElement;
}

function sourceBoxes(root: ParentNode, selector: string): ElementBox[] {
  const boxes: ElementBox[] = [];
  for (const el of root.querySelectorAll<HTMLElement>(selector)) {
    const start = Number(el.dataset.sourceStart);
    const end = Number(el.dataset.sourceEnd);
    if (!Number.isFinite(start) || !Number.isFinite(end)) continue;
    // Not laid out (inside a closed <details>, display: none).
    if (el.getClientRects().length === 0) continue;
    const r = el.getBoundingClientRect();
    boxes.push({ el, start, end, top: r.top, bottom: r.bottom });
  }
  return boxes;
}

/** Height of one line of text in `el`, in pixels. */
function lineHeightOf(el: HTMLElement): number {
  const style = getComputedStyle(el);
  const lh = parseFloat(style.lineHeight);
  return Number.isFinite(lh) ? lh : parseFloat(style.fontSize) * 1.2 || 0;
}

/** Below this, a view counts as scrolled to the top. */
const AT_TOP_PX = 1;

function readState(scroller: HTMLElement, content: string): ViewState {
  return { view: 'read', source: content, scrollTop: scroller.scrollTop };
}

/**
 * The editor's state, its scroll given as the top visible line and how far
 * past that line's top it is, which stays put while CodeMirror corrects
 * scrollTop for lines it had only estimated.
 */
function editState(view: EditorView): ViewState {
  const rect = view.scrollDOM.getBoundingClientRect();
  const line = view.lineBlockAtHeight(rect.top - view.documentTop);
  return {
    view: 'edit',
    source: view.state.doc.toString(),
    topLine: line.from,
    scrollTop: rect.top - (view.documentTop + line.top),
  };
}

function arrive(state: ViewState): void {
  watchInput();
  modeSwitchTrips.arrive(state);
}

/**
 * Where the reader is in the rendered document, for the editor to open at:
 * the top visible block's source range and its height below the top of
 * `scroller`. `content` is the text the view renders. Null at the top of the
 * document or when nothing is rendered.
 */
export function captureReadAnchor(scroller: HTMLElement, prose: ParentNode, content: string): ModeSwitchAnchor | null {
  if (scroller.scrollTop <= AT_TOP_PX) return null;
  const edge = scroller.getBoundingClientRect().top;
  const block = pickTopBlock(sourceBoxes(prose, BLOCK_SELECTOR), edge);
  if (!block) return null;
  return { target: 'edit', source: content, offset: block.start, blockEnd: block.end, top: block.top - edge };
}

/**
 * Scroll the rendered document so the place for `anchor` sits `anchor.top`
 * below the top of `scroller`. `content` is the text the view renders.
 */
export function restoreReadAnchor(
  scroller: HTMLElement,
  prose: ParentNode,
  content: string,
  anchor: ModeSwitchAnchor,
): void {
  placeRead(scroller, prose, content, anchor);
  arrive(readState(scroller, content));
}

function placeRead(scroller: HTMLElement, prose: ParentNode, content: string, anchor: ModeSwitchAnchor): void {
  if (anchor.atTop) {
    scroller.scrollTop = 0;
    return;
  }
  if (anchor.atBottom) {
    scroller.scrollTop = scroller.scrollHeight;
    return;
  }
  const edge = scroller.getBoundingClientRect().top;
  // Back to a place first captured here: the same block, at the same height.
  if (anchor.returning && anchor.blockEnd !== undefined && anchor.source === content) {
    const block = sourceBoxes(prose, BLOCK_SELECTOR)
      .find(b => b.start === anchor.offset && b.end === anchor.blockEnd);
    if (block) {
      scroller.scrollTop = Math.max(0, scroller.scrollTop + (block.top - edge) - anchor.top);
      return;
    }
  }
  const mapped = mapOffset(anchor.source, content, anchor.offset);
  // At a line start (the top visible line, or a cursor put there on the way
  // in), step past the indentation or quote markers to the block itself.
  const offset = mapped === lineStartAt(content, mapped) ? skipLinePrefix(content, mapped) : mapped;
  const target = elementForOffset(sourceBoxes(prose, '[data-source-start][data-source-end]'), offset);
  if (!target) return;
  // A diagram doesn't lay its source out as text: show it from its top.
  const y = target.el.classList.contains('mermaid-diagram')
    ? target.top
    : offsetTop(target, offset, lineHeightOf(target.el));
  scroller.scrollTop = Math.max(0, scroller.scrollTop + (y - edge) - anchor.top);
}

/**
 * Screen top of the editor row holding `pos`: the top of its line box, not
 * of the text in it (coordsAtPos), so it compares with a rendered block's
 * top. Null when the row isn't drawn.
 */
function rowTop(view: EditorView, pos: number): number | null {
  const at = view.coordsAtPos(pos, 1);
  const line = view.lineBlockAt(pos);
  const first = view.coordsAtPos(line.from, 1);
  if (!at || !first) return null;
  // The text sits this far below the top of its line box.
  const leading = first.top - (view.documentTop + line.top);
  return at.top - leading;
}

/**
 * Where the writer is in the editor, for the rendered view to open at: the
 * cursor when it is on screen, else the top visible line. At the top of the
 * document with the cursor at the start, an `atTop` anchor; with the cursor
 * on screen at the very end, an `atBottom` one.
 */
export function captureEditAnchor(view: EditorView): ModeSwitchAnchor | null {
  const scroller = view.scrollDOM;
  const head = view.state.selection.main.head;
  const source = view.state.doc.toString();
  // Still an anchor, not null: the reading view would otherwise jump to a
  // #fragment in the URL rather than stay at the top.
  if (scroller.scrollTop <= AT_TOP_PX && head === 0) return { target: 'read', source, offset: 0, head, top: 0, atTop: true };
  const rect = scroller.getBoundingClientRect();
  const cursor = view.coordsAtPos(head);
  const cursorRow = rowTop(view, head);
  if (cursor && cursorRow !== null && cursor.top >= rect.top && cursor.bottom <= rect.bottom) {
    // On screen at the very end, the last line is in view and only the
    // editor's bottom padding is below it: the reader is at the end of the
    // document, so the reading view opens at its end (scrolled as far as it
    // goes) rather than at the cursor's height, which would stop short.
    const atEnd = head === source.length;
    return { target: 'read', source, offset: head, head, top: cursorRow - rect.top, atBottom: atEnd || undefined };
  }
  const line = view.lineBlockAtHeight(rect.top - view.documentTop);
  return { target: 'read', source, offset: line.from, head, top: view.documentTop + line.top - rect.top };
}

/**
 * Open the editor at `anchor`: the row for its offset `anchor.top` below the
 * top of the editor, and the cursor at the start of that line, or on the
 * first visible row if that is above the screen. Going back to a place first
 * captured in the editor puts back its cursor and row exactly. Returns a
 * function that stops what is still pending, for when the editor closes.
 */
export function restoreEditAnchor(view: EditorView, anchor: ModeSwitchAnchor): () => void {
  const text = view.state.doc.toString();
  // The steps below wait for frames; the editor may be gone by then (Read
  // clicked again at once), and a destroyed editor must not record an
  // arrival over the reading view's.
  let cancelled = false;
  const frame = (run: () => void) => requestAnimationFrame(() => { if (!cancelled) run(); });
  const cancel = () => { cancelled = true; };
  if (anchor.atTop) {
    // As the editor opens anyway: cursor at the start, scrolled to the top
    // with its padding above the first line.
    view.dispatch({ selection: { anchor: 0 } });
    view.scrollDOM.scrollTop = 0;
    frame(() => arrive(editState(view)));
    return cancel;
  }
  const back = anchor.returning && anchor.head !== undefined && anchor.source === text;
  const row = back ? clampOffset(text, anchor.offset) : lineStartAt(text, mapOffset(anchor.source, text, anchor.offset));
  const head = back ? clampOffset(text, anchor.head!) : row;
  // The end of the block the reader was at, for settleEditCursor.
  const blockEnd = !back && anchor.blockEnd !== undefined ? mapOffset(anchor.source, text, anchor.blockEnd) : null;
  view.dispatch({
    selection: { anchor: head },
    // yMargin is negative for a block straddling the top edge, which keeps
    // the line partly scrolled off, as the block was.
    effects: EditorView.scrollIntoView(row, { y: 'start', yMargin: anchor.top }),
  });
  // scrollIntoView lines up the text, not its line box, and works from
  // estimated heights for lines it hasn't drawn. Once the row is drawn, pin
  // it to the exact height.
  frame(() => {
    view.requestMeasure({
      read: v => {
        if (cancelled) return null;
        const top = rowTop(v, row);
        return top === null ? null : top - v.scrollDOM.getBoundingClientRect().top - anchor.top;
      },
      write: (diff, v) => {
        if (cancelled) return;
        if (diff !== null && Math.abs(diff) > 0.5) v.scrollDOM.scrollTop += diff;
        // A measure requested from inside a write isn't always run; wait a frame.
        frame(() => settleEditCursor(v, head, blockEnd));
      },
    });
  });
  return cancel;
}

/**
 * The editor has been placed; note where it now is. First, a cursor left
 * wholly above the screen at the start of a block of several lines (a tall
 * code block or list straddling the top edge) moves to the first of the
 * block's lines that starts on screen, so it stays at a line start in the
 * block the reader was at. A paragraph is one source line, however far it
 * wraps, so its cursor stays at its start.
 */
function settleEditCursor(view: EditorView, head: number, blockEnd: number | null): void {
  const rect = view.scrollDOM.getBoundingClientRect();
  const at = view.coordsAtPos(head);
  if (blockEnd !== null && (!at || at.bottom <= rect.top)) {
    let line = view.lineBlockAtHeight(rect.top - view.documentTop);
    // Cut off at the top: the next line.
    if (view.documentTop + line.top < rect.top - 0.5 && line.to < view.state.doc.length) {
      line = view.lineBlockAt(line.to + 1);
    }
    if (line.from > head && line.from < blockEnd) view.dispatch({ selection: { anchor: line.from } });
  }
  arrive(editState(view));
}

/**
 * Capture the place in whichever view is showing, before a switch unmounts
 * it. `toEdit` is the direction of the switch; `content` is the text the
 * reading view renders.
 */
export function captureModeSwitchAnchor(toEdit: boolean, content: string): ModeSwitchAnchor | null {
  if (toEdit) {
    const scroller = document.querySelector<HTMLElement>('.content-area');
    const prose = scroller?.querySelector('.document-view .prose');
    if (!scroller || !prose) return null;
    return modeSwitchTrips.leave(readState(scroller, content), captureReadAnchor(scroller, prose, content));
  }
  const dom = document.querySelector<HTMLElement>('.source-editor .cm-editor');
  const view = dom ? EditorView.findFromDOM(dom) : null;
  if (!view) return null;
  return modeSwitchTrips.leave(editState(view), captureEditAnchor(view));
}
