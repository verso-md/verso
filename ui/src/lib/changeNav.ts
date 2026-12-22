// Stepping between changes in the Compare view.

/** What the prose diff (see proseDiff.ts) and the source diff's lines mark as changed. */
const CHANGED = '.diff-ins, .diff-del, .diff-block, .diff-format, .added, .removed';
/** Content that separates two changes although it has no text. Not <picture>, whose <img> can be marked. */
const MEDIA = 'img, hr, input, video, audio, svg';

/**
 * The changes in a rendered diff, in reading order. Each is a run of marked elements
 * with nothing unchanged between them, so a replacement (old then new) or a stretch
 * of added paragraphs is one stop.
 */
export function collectChanges(root: Element): Element[][] {
  const changes: Element[][] = [];
  let run: Element[] | null = null;
  const visit = (node: Node) => {
    if (node instanceof Element) {
      if (node.matches(CHANGED)) {
        if (run) run.push(node);
        else changes.push((run = [node]));
        return;
      }
      if (node.matches(MEDIA)) {
        run = null;
        return;
      }
      node.childNodes.forEach(visit);
    } else if (node.nodeType === Node.TEXT_NODE && node.nodeValue?.trim()) {
      run = null;
    }
  };
  root.childNodes.forEach(visit);
  return changes;
}

/**
 * The change to move to among `count`, wrapping at either end. Steps from `current`
 * when there is one, otherwise from the reading position: `topOf` measures a change's
 * top edge relative to the top of the visible area, and is only called in that case.
 * Returns -1 when there are no changes.
 */
export function stepChange(count: number, topOf: (index: number) => number, current: number | null, dir: 1 | -1): number {
  if (count === 0) return -1;
  if (current !== null) return (current + dir + count) % count;
  let below = 0;
  while (below < count && topOf(below) < 0) below++;
  if (dir === 1) return below % count;
  return (below - 1 + count) % count;
}

/** Top and bottom edges, in viewport coordinates. */
export interface Extent {
  top: number;
  bottom: number;
}

/**
 * Whether the reader has scrolled the current change out of view since the last step,
 * so that the next one starts from the reading position. Until the step's own scroll
 * has `settled`, being out of view only means it hasn't arrived. After that, being
 * anywhere but `steppedTo` means the reader has scrolled, by whatever means.
 */
export function hasLeftChange(
  scroll: { settled: boolean; top: number; steppedTo: number },
  change: Extent,
  visible: Extent,
): boolean {
  if (!scroll.settled || Math.abs(scroll.top - scroll.steppedTo) <= 2) return false;
  return change.bottom < visible.top || change.top > visible.bottom;
}

/**
 * The closed `<details>` elements hiding `el`, innermost first. One whose own summary
 * holds `el` isn't among them: a summary shows either way.
 */
export function closedDetails(el: Element): HTMLDetailsElement[] {
  const closed: HTMLDetailsElement[] = [];
  let child = el;
  for (let parent = el.parentElement; parent; child = parent, parent = parent.parentElement) {
    if (!(parent instanceof HTMLDetailsElement) || parent.open) continue;
    if (child !== parent.querySelector(':scope > summary')) closed.push(parent);
  }
  return closed;
}
