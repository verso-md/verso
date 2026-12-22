/**
 * Keyboard focus for the outline, history, and review panels: opening
 * a panel from its toolbar toggle moves focus into it, Escape closes it, and
 * closing it while focus is inside returns focus to the toggle.
 */

export type PanelName = 'outline' | 'history' | 'review';

const FOCUSABLE = 'button:not([disabled]), a[href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

/** The toolbar button that opens and closes `name`. */
export function panelToggle(name: PanelName): HTMLElement | null {
  return document.querySelector<HTMLElement>(`[data-panel-toggle="${name}"]`);
}

/**
 * Move focus into the open panel `name`: its current item (the active outline
 * heading, the revision on screen), else its first control, else the panel
 * itself. Does nothing if the panel isn't rendered.
 */
export function focusPanel(name: PanelName): boolean {
  const panel = document.querySelector<HTMLElement>(`[data-panel="${name}"]`);
  if (!panel) return false;
  const target =
    panel.querySelector<HTMLElement>(`[aria-current]:is(${FOCUSABLE})`) ??
    panel.querySelector<HTMLElement>(FOCUSABLE) ??
    panel;
  if (target === panel && !panel.hasAttribute('tabindex')) panel.tabIndex = -1;
  // Scroll only the panel's own list: the current revision can be far down.
  target.focus({ preventScroll: true });
  if (target !== panel) target.scrollIntoView?.({ block: 'nearest' });
  return document.activeElement === target;
}

export interface PanelFocusOptions {
  name: PanelName;
  /** Close the panel. Called on Escape. */
  close: () => void;
}

/**
 * Svelte action for a panel's root element. Marks it with `data-panel` (for
 * focusPanel), closes it on Escape from inside, and on close returns focus to
 * its toggle if focus was still inside. Focus isn't moved if the user had
 * already put it somewhere else, so closing never steals focus.
 *
 * Focus that falls to <body> fires no focusin, so a press outside the panel
 * also counts as leaving it: clicking plain document text, or a toggle that
 * Safari doesn't focus on click. Focus dropped because its element was
 * removed (an accepted suggestion's card) still counts as inside, and goes
 * back to the toggle rather than being left on <body>.
 *
 * A panel's mobile backdrop (`data-panel-backdrop="<name>"`) is a close button
 * outside the panel node; focus on it counts as inside, so closing the panel
 * from it with the keyboard returns focus to the toggle too.
 */
export function panelFocus(node: HTMLElement, options: PanelFocusOptions) {
  let opts = options;
  node.dataset.panel = opts.name;
  let focusInside = false;

  function inScope(target: EventTarget | null): boolean {
    if (!(target instanceof Node)) return false;
    if (node.contains(target)) return true;
    return target instanceof Element && !!target.closest(`[data-panel-backdrop="${CSS.escape(opts.name)}"]`);
  }

  function onFocusIn(e: FocusEvent) {
    focusInside = inScope(e.target);
  }

  function onPointerDown(e: PointerEvent) {
    if (!inScope(e.target)) focusInside = false;
  }

  // On document, with a scope check, so Escape on the panel's backdrop (a
  // sibling of the panel) closes it too.
  function onKeyDown(e: KeyboardEvent) {
    if (e.key !== 'Escape' || e.isComposing || e.defaultPrevented || !inScope(e.target)) return;
    e.preventDefault();
    opts.close();
  }

  focusInside = inScope(document.activeElement);

  document.addEventListener('focusin', onFocusIn, true);
  document.addEventListener('pointerdown', onPointerDown, true);
  document.addEventListener('keydown', onKeyDown);

  return {
    update(next: PanelFocusOptions) {
      opts = next;
      node.dataset.panel = opts.name;
    },
    destroy() {
      document.removeEventListener('focusin', onFocusIn, true);
      document.removeEventListener('pointerdown', onPointerDown, true);
      document.removeEventListener('keydown', onKeyDown);
      // Focus still in the panel goes back to the toggle, whatever the flag
      // says (a cancelled outside press clears it without moving focus).
      // The flag decides only when focus has dropped to <body>, and focus
      // resting on any other element is never moved.
      const active = document.activeElement;
      const inside = inScope(active);
      const dropped = !active || active === document.body;
      if (!inside && !(dropped && focusInside)) return;
      const toggle = panelToggle(opts.name);
      if (toggle?.isConnected) toggle.focus({ preventScroll: true });
    },
  };
}
