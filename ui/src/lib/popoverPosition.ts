/**
 * Vertical placement for the fixed-position comment/suggestion popovers.
 *
 * A popover opens just below the top of its highlight and grows downward. On a
 * highlight near the bottom of the viewport (or behind an on-screen keyboard),
 * that pushes the popover off-screen. These helpers shift it up just enough to
 * fit, and cap its height when the viewport is too short to show all of it.
 */

export interface PopoverPlacement {
  /** `top` for the anchor element, in layout-viewport px. */
  top: number;
  /** Max height for the popover box, or null when it fits uncapped. */
  maxHeight: number | null;
  /** Placed beside its highlight: on which side (see placePopover's `prefer`). */
  side?: PopoverSide;
}

export type PopoverSide = 'below' | 'above';

export interface PopoverBounds {
  /** Top of the usable area (below the top bar), in layout-viewport px. */
  minTop: number;
  /** Bottom of the usable area (visual viewport bottom), in layout-viewport px. */
  maxBottom: number;
}

/**
 * @param anchorTop preferred anchor top (the highlight's rect.top)
 * @param height    the popover's natural (uncapped) height
 * @param gap       space between anchor top and the popover box (its CSS margin-top)
 * @param bounds    usable vertical area, already inset by any margin
 * @param anchorBottom the highlight's rect.bottom when the popover would sit over
 *                  it (the two overlap horizontally, as on a phone), else null.
 *                  The popover then opens below the highlight, or above it when
 *                  only that fits, so the text it's about stays readable. When
 *                  neither fits whole, it scrolls inside the roomier side (if
 *                  at least MIN_BESIDE_HEIGHT), else covers the highlight.
 * @param prefer    the side it was last placed on, if any: kept while it still
 *                  works (whole or scrolling), so a followed popover doesn't flip.
 */

/** placePopover's placement beside the highlight, or null to fall back to covering it. */
function placeBeside(
  anchorTop: number,
  anchorBottom: number,
  height: number,
  gap: number,
  bounds: PopoverBounds,
  prefer: PopoverSide | null,
): PopoverPlacement | null {
  const below = Math.max(anchorBottom + gap, bounds.minTop);
  // The space above ends at the highlight, or at the visible bottom when the
  // highlight is below it (behind an on-screen keyboard).
  const aboveBottom = Math.min(anchorTop - gap, bounds.maxBottom);
  const whole: Record<PopoverSide, PopoverPlacement | null> = {
    below: below + height <= bounds.maxBottom ? { top: below - gap, maxHeight: null, side: 'below' } : null,
    above: aboveBottom - height >= bounds.minTop ? { top: aboveBottom - height - gap, maxHeight: null, side: 'above' } : null,
  };
  // Scrolling inside one side, if it has room enough to read and reply in.
  const room: Record<PopoverSide, number> = { below: bounds.maxBottom - below, above: aboveBottom - bounds.minTop };
  const capped = (side: PopoverSide): PopoverPlacement | null => {
    if (room[side] < MIN_BESIDE_HEIGHT) return null;
    return side === 'below'
      ? { top: below - gap, maxHeight: room.below, side }
      : { top: bounds.minTop - gap, maxHeight: room.above, side };
  };
  if (prefer) {
    // Already placed on a side: keep to it (whole, then scrolling) until it
    // stops working, so following a scroll doesn't jump across the highlight.
    const other: PopoverSide = prefer === 'below' ? 'above' : 'below';
    return whole[prefer] ?? capped(prefer) ?? whole[other] ?? capped(other);
  }
  // First placement: below, else above, else scrolling in the roomier side.
  const roomier: PopoverSide = room.below >= room.above ? 'below' : 'above';
  return whole.below ?? whole.above ?? capped(roomier);
}

/** Least height for a popover squeezed beside its highlight; less, and it covers it. */
export const MIN_BESIDE_HEIGHT = 240;

export function placePopover(
  anchorTop: number,
  height: number,
  gap: number,
  bounds: PopoverBounds,
  anchorBottom: number | null = null,
  prefer: PopoverSide | null = null,
): PopoverPlacement {
  const available = Math.max(0, bounds.maxBottom - bounds.minTop);
  if (anchorBottom !== null) {
    const beside = placeBeside(anchorTop, anchorBottom, height, gap, bounds, prefer);
    if (beside) return beside;
  }
  if (height > available) {
    // Too tall for the viewport: pin to the top of the usable area and scroll inside.
    // Cap to exactly the available space, so every control can be scrolled into view.
    return { top: bounds.minTop - gap, maxHeight: available };
  }
  let boxTop = anchorTop + gap;
  if (boxTop + height > bounds.maxBottom) boxTop = bounds.maxBottom - height;
  if (boxTop < bounds.minTop) boxTop = bounds.minTop;
  return { top: boxTop - gap, maxHeight: null };
}

function readTopbarHeight(): number {
  const raw = getComputedStyle(document.documentElement).getPropertyValue('--topbar-height').trim();
  const m = raw.match(/^(-?\d+(?:\.\d+)?)px$/i);
  return m ? Number.parseFloat(m[1]) : 0;
}

/** Fired on `.popover` when keepPopoverInViewport changes its height cap. */
export const POPOVER_RESIZED = 'verso:popover-resized';

/** The highlight a popover belongs to; `bottom` as for `placePopover`'s anchorBottom. */
export interface PopoverAnchor {
  top: number;
  bottom: number | null;
}

/**
 * Svelte action for a `position: fixed` wrapper around a `.popover`. Keeps the
 * popover inside the visual viewport by adjusting the wrapper's `top`. When the
 * popover must scroll, sets `--popover-max-height` and `data-capped` on the wrapper.
 */
export function keepPopoverInViewport(node: HTMLElement, anchor: PopoverAnchor) {
  const MARGIN = 8;
  let preferred = anchor;
  let side: PopoverSide | null = null;
  // The popover the side was chosen for. DocumentView keys only the content,
  // so switching threads or suggestions swaps the .popover under this wrapper.
  let sideFor: HTMLElement | null = null;
  let frame = 0;
  let lastMaxHeight: number | null = null;
  let lastFocused: Element | null = null;

  function update() {
    frame = 0;
    const popover = node.querySelector<HTMLElement>('.popover');
    if (!popover) return;
    // A new popover starts fresh; only following one keeps its side.
    if (popover !== sideFor) {
      side = null;
      sideFor = popover;
    }
    // Measure the natural height with the cap lifted. While capped, the popover's
    // children can be laid out to fit the cap (CommentPopover shrinks its thread),
    // so scrollHeight alone would report the capped height and the cap would
    // toggle off and on. Lifting and restoring the attribute in the same frame
    // causes no visible change, but the forced layout can clamp scroll offsets,
    // so save them first and restore them once the cap is back. scrollHeight
    // excludes borders, so add them back.
    // Only the popover, its sections (e.g. the comment thread) and textareas can
    // scroll, so don't read offsets from every comment in the thread.
    const candidates = [popover, ...popover.children, ...popover.querySelectorAll('textarea')];
    const scrolled = candidates
      .filter((el): el is HTMLElement => el instanceof HTMLElement)
      .filter((el) => el.scrollTop > 0)
      .map((el) => [el, el.scrollTop] as const);
    delete node.dataset.capped;
    const cs = getComputedStyle(popover);
    const borders = (Number.parseFloat(cs.borderTopWidth) || 0) + (Number.parseFloat(cs.borderBottomWidth) || 0);
    const height = popover.scrollHeight + borders;
    const gap = Number.parseFloat(cs.marginTop) || 0;
    const vv = window.visualViewport;
    const vvTop = vv ? vv.offsetTop : 0;
    const vvBottom = vv ? vv.offsetTop + vv.height : window.innerHeight;
    const placement = placePopover(preferred.top, height, gap, {
      minTop: Math.max(vvTop, readTopbarHeight()) + MARGIN,
      maxBottom: vvBottom - MARGIN,
    }, preferred.bottom, side);
    // Following a scroll, stay on the side chosen so far while it still works,
    // rather than jumping across the highlight as soon as the other fits better.
    if (placement.side) side = placement.side;
    node.style.top = `${placement.top}px`;
    if (placement.maxHeight === null) {
      node.style.removeProperty('--popover-max-height');
      delete node.dataset.capped;
    } else {
      node.style.setProperty('--popover-max-height', `${placement.maxHeight}px`);
      node.dataset.capped = '';
    }
    // Restore offsets once the final layout is in place, before any focus scroll.
    for (const [el, top] of scrolled) el.scrollTop = top;
    // While capped, reveal the focused field when the cap changes (e.g. the
    // on-screen keyboard opened over the reply box) or focus moves to a new
    // field (e.g. IdentityForm focuses its input with preventScroll). Leave the
    // same field alone otherwise, so the user's own scrolling isn't undone.
    const focused = document.activeElement;
    if (placement.maxHeight !== null
        && (placement.maxHeight !== lastMaxHeight || focused !== lastFocused)
        && focused instanceof HTMLElement && node.contains(focused)) {
      focused.scrollIntoView({ block: 'nearest' });
    }
    const capChanged = placement.maxHeight !== lastMaxHeight;
    lastMaxHeight = placement.maxHeight;
    lastFocused = focused;
    // The cap lands a frame after the content that caused it, so a section
    // that had just scrolled to its end (a new reply) can be left short of it.
    // Let the popover's content settle its own scroll against the new height.
    if (capChanged) popover.dispatchEvent(new CustomEvent(POPOVER_RESIZED));
  }

  function schedule() {
    if (!frame) frame = requestAnimationFrame(update);
  }

  // Observe the popover's children, not the popover itself: once its height is
  // capped, content growth (replies, identity form) no longer resizes the box.
  const ro = new ResizeObserver(schedule);
  function observeChildren() {
    ro.disconnect();
    const popover = node.querySelector<HTMLElement>('.popover');
    if (!popover) return;
    ro.observe(popover);
    for (const child of Array.from(popover.children)) ro.observe(child);
  }
  const mo = new MutationObserver(() => { observeChildren(); schedule(); });
  mo.observe(node, { childList: true, subtree: true });
  observeChildren();

  const vv = window.visualViewport;
  vv?.addEventListener('resize', schedule);
  vv?.addEventListener('scroll', schedule);
  window.addEventListener('resize', schedule);
  // Focus can move without any layout change; re-run so a newly focused field is revealed.
  node.addEventListener('focusin', schedule);
  update();

  return {
    update(next: PopoverAnchor) {
      preferred = next;
      update();
    },
    destroy() {
      if (frame) cancelAnimationFrame(frame);
      ro.disconnect();
      mo.disconnect();
      vv?.removeEventListener('resize', schedule);
      vv?.removeEventListener('scroll', schedule);
      window.removeEventListener('resize', schedule);
      node.removeEventListener('focusin', schedule);
    },
  };
}
