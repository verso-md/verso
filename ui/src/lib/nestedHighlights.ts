/**
 * Comment and suggestion highlights are `<mark>` elements that nest when their
 * anchors overlap: a suggestion over a few words inside a commented sentence
 * becomes a `mark.suggestion-hl` inside a `mark.comment-hl`. A click on the
 * inner text reaches both marks, so each mark's handler uses these helpers to
 * act only when it is the innermost one, and the popover it opens links to the
 * marks enclosing it.
 */

/** A link in a popover's "Also on this text" row. */
export interface AlsoOnTextLink {
  label: string;
  open: () => void;
}

export const HIGHLIGHT_SELECTOR = 'mark.comment-hl, mark.suggestion-hl';

/** The innermost comment or suggestion mark containing `target`, if any. */
export function innermostHighlight(target: EventTarget | null): HTMLElement | null {
  const el = target instanceof Element ? target : target instanceof Node ? target.parentElement : null;
  return (el?.closest(HIGHLIGHT_SELECTOR) as HTMLElement | null) ?? null;
}

/** Comment and suggestion marks enclosing `mark`, innermost first, stopping at `root`. */
export function enclosingHighlights(mark: HTMLElement, root: Element | null): HTMLElement[] {
  const out: HTMLElement[] = [];
  let el = mark.parentElement;
  while (el && el !== root) {
    if (el.matches(HIGHLIGHT_SELECTOR)) out.push(el);
    el = el.parentElement;
  }
  return out;
}

/**
 * A finder for `mark`'s highlight after the marks are re-rendered. A comment
 * mark is matched by any of its comment ids rather than the whole id list, so
 * it is still found when a comment joins the group or one of them is resolved.
 *
 * When one highlight is split across several marks, this returns the first
 * fragment in document order, which may not be the one the user was looking at.
 */
export function highlightFinder(mark: HTMLElement): (root: Element) => HTMLElement | null {
  if (mark.classList.contains('suggestion-hl')) {
    const selector = `mark.suggestion-hl[data-suggestion-id="${CSS.escape(mark.dataset.suggestionId ?? '')}"]`;
    return root => root.querySelector<HTMLElement>(selector);
  }
  const ids = new Set((mark.dataset.commentIds ?? '').split(',').filter(Boolean));
  return root =>
    Array.from(root.querySelectorAll<HTMLElement>('mark.comment-hl'))
      .find(m => (m.dataset.commentIds ?? '').split(',').some(id => ids.has(id))) ?? null;
}

/** The comment or suggestion ids a highlight mark stands for. */
export function highlightIds(mark: HTMLElement): string[] {
  const raw = mark.classList.contains('suggestion-hl') ? mark.dataset.suggestionId : mark.dataset.commentIds;
  return (raw ?? '').split(',').filter(Boolean);
}

/**
 * Link text for a highlight mark: its tooltip ("Comment by Alice"), which
 * names the author so two enclosing comments read differently, else a count
 * such as "1 comment", "2 comments", or "1 suggested edit".
 */
export function highlightLinkLabel(mark: HTMLElement): string {
  if (mark.title) return mark.title;
  if (mark.classList.contains('suggestion-hl')) {
    const status = mark.dataset.status;
    return status && status !== 'pending'
      ? `1 suggested edit (${status.replaceAll('_', ' ')})`
      : '1 suggested edit';
  }
  const count = (mark.dataset.commentIds ?? '').split(',').filter(Boolean).length || 1;
  return count === 1 ? '1 comment' : `${count} comments`;
}

/**
 * Put one highlight's marks in the tab order as buttons: Enter or Space
 * opens the popover. A highlight split across several marks (it crosses
 * paragraphs or inline code) is one tab stop, at its first mark; the rest stay
 * focusable so focus can return to whichever one was clicked.
 *
 * A mark can sit inside another interactive element: a suggestion inside a
 * comment mark, or a highlight over link text inside an `<a>`. Keyboard
 * behavior is still right (the keydown handler acts only when the mark itself
 * is the target, and prevents the default), but screen readers may flatten
 * the inner control.
 */
export function makeHighlightFocusable(marks: HTMLElement[]): void {
  marks.forEach((mark, i) => {
    if (i === 0) {
      // Only the tab stop is announced as a button; the other marks of a split
      // highlight would read as more copies of it.
      mark.setAttribute('role', 'button');
      mark.setAttribute('aria-haspopup', 'dialog');
      mark.tabIndex = 0;
    } else {
      mark.tabIndex = -1;
    }
  });
}

/**
 * Put back the tab stops mergeStackedStops took, before a highlight pass
 * labels the marks again, so a comment whose stacked suggestion is gone gets
 * its stop back.
 */
// Each highlight mergeStackedStops took out of the tab order, and the stop
// it merged into. Weak, so marks a redraw throws away don't linger.
const mergedInto = new WeakMap<HTMLElement, HTMLElement>();

export function unmergeStackedStops(root: Element): void {
  root.querySelectorAll<HTMLElement>('mark[data-stacked]').forEach(m => {
    mergedInto.delete(m);
    m.removeAttribute('data-stacked');
    m.setAttribute('role', 'button');
    m.setAttribute('aria-haspopup', 'dialog');
    m.tabIndex = 0;
  });
}

/**
 * The tab stop standing for `mark`: itself, or for a highlight merged into a
 * stack by mergeStackedStops, the stop it was merged into. Recorded at merge
 * time rather than found as the first stop inside it: a partial highlight
 * nested between the two keeps its own stop and would come first.
 */
export function stackedStop(mark: HTMLElement): HTMLElement {
  const stop = mark.dataset.stacked === undefined ? undefined : mergedInto.get(mark);
  return stop && stop.isConnected ? stop : mark;
}

/**
 * One tab stop for highlights stacked on the same text: a suggestion
 * over exactly the words a comment covers is two nested marks with the same
 * text, and two stops that land on the same place. The innermost keeps the
 * stop; each enclosing highlight over the same text leaves the tab order, and
 * the inner one's popover links to it ("Also on this text"). Its name
 * lists both ("Suggested edit by Bob; also Comment by Alice: the words").
 *
 * Run after the marks are labelled, and after unmergeStackedStops. Two
 * highlights are stacked when they start and end at the same place in the
 * text, measured across all of their marks (one split around a link or over
 * paragraphs). Comparing text instead would merge different passages that
 * read the same, and miss one highlight split into more marks than the other.
 */
export function mergeStackedStops(root: Element): void {
  const marks = Array.from(root.querySelectorAll<HTMLElement>(HIGHLIGHT_SELECTOR));
  // Each lookup scans the document, so a highlight's span is measured once a pass.
  const spans = new Map<HTMLElement, string>();
  const spanOf = (m: HTMLElement) => {
    let span = spans.get(m);
    if (span === undefined) {
      const frags = highlightFragments(root, m);
      const last = frags[frags.length - 1];
      const start = textOffsetIn(root, frags[0]);
      const end = textOffsetIn(root, last) + (last.textContent ?? '').length;
      span = `${start}:${end}`;
      spans.set(m, span);
    }
    return span;
  };
  // Innermost first, so the deepest mark of a stack keeps the stop.
  for (const mark of marks.reverse()) {
    if (mark.tabIndex !== 0) continue;
    // Measuring a span reads the text before it, so only for nested stops.
    const enclosing = enclosingHighlights(mark, root).filter(outer => outer.tabIndex === 0);
    if (enclosing.length === 0) continue;
    const span = spanOf(mark);
    // An enclosing highlight that covers more than this one keeps its own stop.
    const stacked = enclosing.filter(outer => spanOf(outer) === span);
    if (stacked.length === 0) continue;
    // A redraw may have put focus back on a mark that loses its stop here;
    // move it to the stop that stands for it, or the next Tab revisits the text.
    const focused = document.activeElement;
    for (const outer of stacked) {
      mergedInto.set(outer, mark);
      outer.dataset.stacked = '';
      outer.removeAttribute('role');
      outer.removeAttribute('aria-haspopup');
      outer.removeAttribute('aria-label');
      outer.tabIndex = -1;
    }
    if (focused instanceof HTMLElement && stacked.includes(focused)) mark.focus({ preventScroll: true });
    const kinds = [mark.title, ...stacked.map(o => o.title)].filter(Boolean);
    if (kinds.length > 1) {
      const text = highlightFragments(root, mark).map(f => f.textContent ?? '').join(' ');
      mark.setAttribute('aria-label', highlightAriaLabel(`${kinds[0]}; also ${kinds.slice(1).join('; ')}`, text));
    }
  }
}

/**
 * Run `redraw`, a highlight pass that unwraps and rewraps marks under `root`,
 * keeping keyboard focus on the highlight that had it. Otherwise a live
 * update (a reply, a new suggestion) would drop focus from the highlight a
 * reader had tabbed to back to the page.
 */
export function keepingHighlightFocus(root: Element, redraw: () => void): void {
  const active = document.activeElement;
  const mark = active instanceof HTMLElement && active.matches(HIGHLIGHT_SELECTOR) && root.contains(active) ? active : null;
  const find = mark ? highlightFinder(mark) : null;
  try {
    redraw();
  } finally {
    // Only if focus was actually lost, never taking it from somewhere new.
    const now = document.activeElement;
    if (find && (now === null || now === document.body)) {
      find(root)?.focus({ preventScroll: true });
    }
  }
}

/** Characters of text in `root` before `node` starts. */
export function textOffsetIn(root: Node, node: Node): number {
  const range = document.createRange();
  range.setStart(root, 0);
  range.setEndBefore(node);
  return range.toString().length;
}

/** A collapsed range `offset` characters into the text of `root`. */
function pointAt(root: Element, offset: number): Range {
  const range = document.createRange();
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
  let left = offset;
  let n: Node | null;
  while ((n = walker.nextNode())) {
    const len = (n as Text).data.length;
    // At a node's end, take the next node's start: the place after a mark
    // that ended there, not inside it.
    if (left < len) {
      range.setStart(n, left);
      return range;
    }
    left -= len;
  }
  range.selectNodeContents(root);
  range.collapse(false);
  return range;
}

/**
 * The highlight tab stop to move focus to when the focused highlight is gone
 * (its suggestion was accepted or rejected, its thread resolved): the
 * innermost one still covering `offset` (a textOffsetIn of the old one; an
 * enclosing comment outlives a nested suggestion), else the first starting at
 * or after it, else the last one before it. Text before an edit is unchanged
 * by it, so the offset still marks the same place in the redrawn document.
 */
export function highlightNear(root: Element, offset: number): HTMLElement | null {
  const point = pointAt(root, offset);
  // Coverage counts every mark, so a split highlight still covers the place
  // from a later fragment (one over several paragraphs); focus then goes to
  // that highlight's tab stop, its first fragment.
  const stopOf = (mark: HTMLElement) => {
    if (mark.tabIndex === 0) return mark;
    const first = highlightFinder(mark)(root);
    return first && first.tabIndex === 0 ? first : stackedStop(first ?? mark);
  };
  let covering: HTMLElement | null = null;
  let before: HTMLElement | null = null;
  for (const mark of root.querySelectorAll<HTMLElement>(HIGHLIGHT_SELECTOR)) {
    // comparePoint: 1 when the mark's start (or end) comes after the point.
    if (point.comparePoint(mark, 0) >= 0) {
      if (covering) return stopOf(covering);
      // A later fragment of a highlight that started earlier isn't a stop.
      if (mark.tabIndex === 0) return mark;
      continue;
    }
    // Marks nest, so a later covering mark is an inner one.
    if (point.comparePoint(mark, mark.childNodes.length) > 0) covering = mark;
    if (mark.tabIndex === 0) before = mark;
  }
  return covering ? stopOf(covering) : before;
}

/**
 * Every mark of `mark`'s highlight under `root`, in document order: one per
 * paragraph or inline span it was split across. A comment group's marks share
 * the same id list; a suggestion's share its id.
 */
export function highlightFragments(root: Element, mark: HTMLElement): HTMLElement[] {
  const selector = mark.classList.contains('suggestion-hl')
    ? `mark.suggestion-hl[data-suggestion-id="${CSS.escape(mark.dataset.suggestionId ?? '')}"]`
    : `mark.comment-hl[data-comment-ids="${CSS.escape(mark.dataset.commentIds ?? '')}"]`;
  const found = Array.from(root.querySelectorAll<HTMLElement>(selector));
  return found.includes(mark) ? found : [mark];
}

/**
 * Accessible name for a highlight tab stop: what it is, then the text it
 * covers ("Comment by Alice: some words"), so a screen reader announces the
 * kind first rather than only as a description. A long passage is cut at a
 * word after `max` characters: the name is for finding the highlight, and the
 * popover it opens quotes the passage.
 */
export function highlightAriaLabel(kind: string, text: string, max = 160): string {
  let t = text.replace(/\s+/g, ' ').trim();
  if (t.length > max) {
    const cut = t.lastIndexOf(' ', max);
    t = t.slice(0, cut > max / 2 ? cut : max) + '…';
  }
  return `${kind}: ${t}`;
}
