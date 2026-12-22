// Which outline heading is "active" for the current scroll position.

export interface HeadingPosition {
  id: string;
  /** Top edge in viewport coordinates (getBoundingClientRect().top). */
  top: number;
}

export interface ScrollView {
  /** Top and bottom of the scroll container, in viewport coordinates. */
  top: number;
  bottom: number;
  /** Whether the container is scrolled (within a pixel or two) to the end. */
  atEnd: boolean;
}

/**
 * Where a heading has to be for its section to count as the one being read:
 * a quarter of the way down the view, but never closer to the top than a
 * heading scrolled there by the outline (topbar offset plus its own height).
 */
export function readingLine(view: Pick<ScrollView, 'top' | 'bottom'>): number {
  return view.top + Math.max(96, (view.bottom - view.top) * 0.25);
}

/**
 * The section being read: the last heading that has scrolled past the reading
 * line. Before the first heading reaches it, the first heading if it is on
 * screen. At the end of the document the last heading on screen wins, since
 * short final sections can never scroll up to the line.
 *
 * `headings` must be in document order.
 */
export function activeHeadingAt(headings: HeadingPosition[], view: ScrollView): string | null {
  if (headings.length === 0) return null;
  if (view.atEnd) {
    let last: string | null = null;
    for (const h of headings) if (h.top < view.bottom) last = h.id;
    if (last) return last;
  }
  const line = readingLine(view);
  let active: string | null = null;
  for (const h of headings) {
    if (h.top <= line) active = h.id;
    else break;
  }
  if (active) return active;
  return headings[0].top < view.bottom ? headings[0].id : null;
}

/**
 * The scrollTop that brings an item at [itemTop, itemBottom) (offsets within
 * the list's content) fully into a list showing [scrollTop, scrollTop +
 * height), moving as little as possible, or null when it's already in view.
 */
export function scrollToKeepInView(itemTop: number, itemBottom: number, scrollTop: number, height: number, margin = 24): number | null {
  if (itemTop - margin < scrollTop) return Math.max(0, itemTop - margin);
  if (itemBottom + margin > scrollTop + height) return itemBottom + margin - height;
  return null;
}
