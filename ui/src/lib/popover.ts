/**
 * Behavior shared by the comment and suggestion popovers: Escape,
 * dismissal on an outside press without a backdrop, and focus in and back.
 */

export interface PopoverBehaviorOptions {
  /** Close the popover. Called on an outside press. */
  onDismiss: () => void;
  /** Called on Escape. Lets a popover cancel an inner step (e.g. a form) first. */
  onEscape: () => void;
  /**
   * Where focus goes when the popover closes: the highlight it belongs to.
   * Falls back to whatever had focus when the popover opened.
   */
  returnFocus?: () => HTMLElement | null;
  /**
   * Where the dialog sits in tab order: just after this element. Defaults to
   * `returnFocus()`. Differs when that is a highlight's continuation
   * fragment (not a tab stop): Escape returns to the fragment clicked, Tab
   * order uses the highlight's tab stop.
   */
  tabAnchor?: () => HTMLElement | null;
}

/**
 * Svelte action for a popover's dialog element.
 *
 * - Focuses the dialog on open and, when it closes while focus is still in it,
 *   moves focus back to `returnFocus()` (or the element focused before it opened).
 *   Focus isn't moved back after an outside press, or if the user already put
 *   focus somewhere else, so it never steals focus from what they chose.
 * - Escape calls `onEscape`.
 * - Tab order treats the dialog as if it sat right after its highlight
 *   (`returnFocus()`), not at the end of the page where it is in the DOM:
 *   see popoverTabTarget. The popover stays open when focus leaves it.
 * - A press outside the dialog calls `onDismiss`, and the press still reaches
 *   its target, so one click on a sidebar button closes the popover and opens
 *   the panel. Mouse and pen dismiss on `pointerdown`; touch waits for a tap
 *   (`pointerup` without the browser taking the gesture over for scrolling),
 *   so scrolling the page doesn't close the popover.
 */
export function popoverBehavior(node: HTMLElement, options: PopoverBehaviorOptions) {
  let opts = options;
  const opener = document.activeElement instanceof HTMLElement && document.activeElement !== document.body
    ? document.activeElement
    : null;
  let focusInside = false;
  let touchPending = false;

  function isOutside(target: EventTarget | null): boolean {
    return !(target instanceof Node && node.contains(target));
  }

  // A press on a scroll container's own scrollbar targets the container. Treat
  // dragging the scrollbar like wheel or touch scrolling, which don't dismiss.
  function onScrollbar(e: PointerEvent): boolean {
    const el = e.target;
    if (!(el instanceof HTMLElement)) return false;
    return (el.clientWidth > 0 && el.offsetWidth > el.clientWidth && e.offsetX >= el.clientWidth)
      || (el.clientHeight > 0 && el.offsetHeight > el.clientHeight && e.offsetY >= el.clientHeight);
  }

  function dismiss() {
    focusInside = false; // the user is moving on to whatever they pressed
    opts.onDismiss();
  }

  function onPointerDown(e: PointerEvent) {
    if (!isOutside(e.target)) return;
    if (e.pointerType === 'touch') {
      touchPending = true;
      return;
    }
    // Only the primary button: a right-click or middle-click on the page
    // shouldn't close the popover behind the context menu.
    if (e.button !== 0 || onScrollbar(e)) return;
    dismiss();
  }

  function onPointerUp(e: PointerEvent) {
    if (e.pointerType !== 'touch' || !touchPending) return;
    touchPending = false;
    if (isOutside(e.target)) dismiss();
  }

  function onPointerCancel() {
    touchPending = false;
  }

  function onFocusIn(e: FocusEvent) {
    focusInside = !isOutside(e.target);
  }

  function onKeyDown(e: KeyboardEvent) {
    if (e.key === 'Tab') {
      onTab(e);
      return;
    }
    if (e.key !== 'Escape' || e.isComposing || e.defaultPrevented) return;
    e.preventDefault();
    opts.onEscape();
  }

  function onTab(e: KeyboardEvent) {
    if (e.defaultPrevented || e.isComposing || e.altKey || e.ctrlKey || e.metaKey) return;
    const active = document.activeElement;
    if (!(active instanceof HTMLElement)) return;
    const inside = node.contains(active);
    // Only the popover, a highlight (the anchor is one), and a Tab that would
    // enter the popover from outside are rerouted. Finding the native next
    // stop checks visibility lazily, so Tab elsewhere costs a selector query,
    // not a layout query per tab stop.
    // Shift+Tab onto a highlight may be onto the anchor from the stop after
    // it, which in the virtual order goes into the dialog instead.
    const nativeNext = nativeTabStop(active, e.shiftKey);
    const enteringNatively = !inside && !!nativeNext && node.contains(nativeNext);
    const backOntoMark = e.shiftKey && nativeNext?.tagName === 'MARK';
    if (!inside && !enteringNatively && !backOntoMark && active.tagName !== 'MARK') return;
    const anchor = (opts.tabAnchor ?? opts.returnFocus)?.() ?? null;
    if (!anchor?.isConnected) return;
    if (!inside && !enteringNatively && active !== anchor && !(e.shiftKey && nativeNext === anchor)) return;
    const target = popoverTabTarget(node, anchor, active, e.shiftKey);
    // Same as native order (e.g. between the dialog's own controls): leave it.
    if (target === undefined || target === nativeNext) return;
    e.preventDefault();
    // Scrolls into view like native Tab would.
    target?.focus();
  }

  // Capture, so a target that stops propagation still dismisses the popover.
  document.addEventListener('pointerdown', onPointerDown, true);
  document.addEventListener('pointerup', onPointerUp, true);
  document.addEventListener('pointercancel', onPointerCancel, true);
  document.addEventListener('focusin', onFocusIn, true);
  window.addEventListener('keydown', onKeyDown);

  // Focus the dialog itself, not its first control: in a suggestion popover
  // that is Accept, which a held Enter key could then activate.
  node.focus({ preventScroll: true });
  focusInside = document.activeElement === node;

  return {
    update(next: PopoverBehaviorOptions) {
      opts = next;
    },
    destroy() {
      document.removeEventListener('pointerdown', onPointerDown, true);
      document.removeEventListener('pointerup', onPointerUp, true);
      document.removeEventListener('pointercancel', onPointerCancel, true);
      document.removeEventListener('focusin', onFocusIn, true);
      window.removeEventListener('keydown', onKeyDown);
      // When another popover replaces this one, its node.focus() fires a focusin
      // outside this node, which clears focusInside here, so this popover leaves
      // focus in the new one (either mount order). See the "replaced" tests.
      if (!focusInside) return;
      const target = opts.returnFocus?.() ?? opener;
      if (target?.isConnected) target.focus({ preventScroll: true });
    },
  };
}

const TABBABLE = 'a[href], button:not([disabled]), input:not([disabled]):not([type="hidden"]), select:not([disabled]), textarea:not([disabled]), [tabindex]';

const isTabStop = (el: HTMLElement) =>
  el.tabIndex >= 0 && !el.closest('[inert], [hidden]') && (el.checkVisibility?.() ?? true);

/** Elements under `root` that Tab stops on, in tab order (all at tabindex 0 here). */
function tabStops(root: ParentNode): HTMLElement[] {
  return Array.from(root.querySelectorAll<HTMLElement>(TABBABLE)).filter(isTabStop);
}

/** Where the browser's Tab (or Shift+Tab) from `active` would go, checking only as far as needed. */
function nativeTabStop(active: HTMLElement, back: boolean): HTMLElement | null {
  const all = Array.from(document.querySelectorAll<HTMLElement>(TABBABLE));
  const step = back ? -1 : 1;
  for (let i = all.indexOf(active) + step; i >= 0 && i < all.length; i += step) {
    if (isTabStop(all[i])) return all[i];
  }
  return null;
}

/**
 * Where Tab (or Shift+Tab) from `active` goes while `dialog` is open for
 * `anchor`: the tab order as if the dialog sat right after its highlight,
 * rather than at the end of the page where it is in the DOM. So Tab from the
 * highlight enters the dialog, Tab from the dialog's end continues after the
 * highlight, and Tab past the document's end skips the dialog to reach what
 * follows (the side panels) instead of cycling back through it.
 *
 * Returns `undefined` to leave the key to the browser (nothing to reroute, or
 * the end of the page), else the element to focus.
 */
export function popoverTabTarget(
  dialog: HTMLElement,
  anchor: HTMLElement,
  active: HTMLElement,
  back: boolean,
  all: HTMLElement[] = tabStops(document),
): HTMLElement | undefined {
  const outside = all.filter(s => !dialog.contains(s));
  const insideStops = all.filter(s => dialog.contains(s));
  const at = outside.indexOf(anchor);
  if (at < 0) return undefined;
  const order = [...outside.slice(0, at + 1), ...(insideStops.length ? insideStops : [dialog]), ...outside.slice(at + 1)];
  let i = order.indexOf(active);
  // With no stops of its own the dialog is its own slot in `order`.
  if (i < 0 && dialog.contains(active) && !insideStops.length) i = order.indexOf(dialog);
  if (i < 0 && dialog.contains(active)) {
    // Focused inside without being a tab stop: the dialog itself on open, or
    // an explanation focused after a refused action (tabindex="-1"). Step
    // from where it sits among the dialog's stops: Tab goes to the first stop
    // after it (else on past the highlight), Shift+Tab to the last stop
    // before it (else the highlight).
    const after = insideStops.findIndex(s => !!(active.compareDocumentPosition(s) & Node.DOCUMENT_POSITION_FOLLOWING));
    const first = order.indexOf(insideStops[0]);
    const pos = after < 0 ? first + insideStops.length : first + after;
    // `pos` is the slot it would occupy; Tab takes it, Shift+Tab the one before.
    return order[back ? pos - 1 : pos];
  }
  if (i < 0) return undefined;
  return order[i + (back ? -1 : 1)];
}

/**
 * Calls `onOpen` whenever one of `stores` goes from closed to open; the
 * current values at subscription time don't count. Returns an unsubscriber.
 * DocumentView uses it to close popovers when a side panel opens.
 */
export function onAnyOpened(
  stores: { subscribe: (run: (open: boolean) => void) => () => void }[],
  onOpen: () => void,
): () => void {
  const unsubs = stores.map(store => {
    let wasOpen: boolean | undefined;
    return store.subscribe(open => {
      if (open && wasOpen === false) onOpen();
      wasOpen = open;
    });
  });
  return () => unsubs.forEach(u => u());
}

/**
 * Wraps `attempt` so it runs until it reports success (returns true), then
 * never again. For work scheduled from several triggers (e.g. `scrollend` and
 * a fallback timer) that must happen once.
 */
export function untilDone(attempt: () => boolean): () => void {
  let done = false;
  return () => {
    if (!done) done = attempt();
  };
}

export interface PopoverPlacementInput {
  /** Right edge of the highlight the popover belongs to. */
  highlightRight: number;
  /** Right edge of the text column, or null if unknown. */
  columnRight: number | null;
  /** Edges of the area the popover may cover (excludes docked side panels). */
  boundsLeft?: number;
  boundsRight: number;
  viewportWidth: number;
}

export interface PopoverPlacementX {
  left: number;
  width: number;
}

export const POPOVER_WIDTH = 320;
/**
 * Narrowest the popover gets to stay clear of docked panels. Below this the
 * comment thread and its buttons stop being usable, so in a content area that
 * narrow (e.g. 800px with history and review both docked) it keeps this width
 * and may overlap a panel.
 */
export const POPOVER_MIN_WIDTH = 240;
const EDGE_MARGIN = 16;
const GAP = 12;

/**
 * Left edge and width for a fixed-position popover. Prefers the right margin
 * beside the text column, so the popover doesn't cover the text being
 * discussed (or the rest of a table or code block). Without room there, it
 * opens just right of the highlight, clamped to the content area so it
 * doesn't cover a docked side panel, and narrowed (down to
 * POPOVER_MIN_WIDTH) when the content area is narrower than the popover.
 */
export function popoverPlacementX({
  highlightRight,
  columnRight,
  boundsLeft = 0,
  boundsRight,
  viewportWidth,
}: PopoverPlacementInput): PopoverPlacementX {
  const left = Math.max(0, boundsLeft);
  const right = Math.min(boundsRight, viewportWidth);
  const available = right - left - 2 * EDGE_MARGIN;
  const width = Math.min(
    POPOVER_WIDTH,
    viewportWidth - 2 * EDGE_MARGIN,
    Math.max(available, POPOVER_MIN_WIDTH),
  );
  if (columnRight !== null) {
    const x = Math.max(columnRight, highlightRight) + GAP;
    if (x + width + EDGE_MARGIN <= right) return { left: x, width };
  }
  const x = Math.min(highlightRight + GAP, right - width - EDGE_MARGIN);
  // When even the minimum width doesn't fit, stay inside the viewport.
  const lo = available >= width ? left + EDGE_MARGIN : EDGE_MARGIN;
  return { left: Math.max(lo, Math.min(x, viewportWidth - width - EDGE_MARGIN)), width };
}
