/**
 * Decide how the touch-device `selectionchange` handler should react once the
 * selection has settled.
 *
 * - `show`: a fresh non-empty selection — (re)build the tooltip for it.
 * - `dismiss`: the selection collapsed and nothing is holding the tooltip open.
 * - `keep`: leave the tooltip as-is.
 *
 * A collapsed selection must not dismiss an open composer (identity, comment or
 * suggest form): wrapping the pending range in a highlight `<mark>` collapses
 * the native selection, and iOS collapses it on any tap. Closing the composer
 * is left to explicit actions — Cancel, Escape, or a tap outside the tooltip.
 */
export function touchSelectionAction(opts: {
  hasSelection: boolean;
  composerOpen: boolean;
  focusInTooltip: boolean;
}): 'show' | 'dismiss' | 'keep' {
  if (opts.hasSelection) return 'show';
  if (opts.composerOpen || opts.focusInTooltip) return 'keep';
  return 'dismiss';
}

/** True when a pointer event on a touch device should close an open composer. */
export function isTapOutsideComposer(composerOpen: boolean, target: EventTarget | null): boolean {
  if (!composerOpen) return false;
  return !(target instanceof Element && target.closest('.tooltip'));
}
