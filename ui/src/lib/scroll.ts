/**
 * How a script-driven scroll should move: instantly under
 * `prefers-reduced-motion: reduce` (CSS `scroll-behavior` doesn't reach a
 * `behavior: 'smooth'` passed from script), smoothly otherwise.
 */
export function scrollBehavior(): ScrollBehavior {
  const reduce = typeof window.matchMedia === 'function' && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  return reduce ? 'auto' : 'smooth';
}

/**
 * Scrolls an element into view with a top offset to account for the fixed topbar.
 * Uses manual scrollTo() instead of scrollIntoView() because Android Chrome does
 * not reliably apply scroll-padding-top to JS scrollIntoView() calls.
 */
export function scrollIntoViewWithOffset(el: Element): void {
  const container = el.closest('.content-area');

  if (!(container instanceof HTMLElement)) {
    el.scrollIntoView({ behavior: scrollBehavior(), block: 'start' });
    return;
  }

  const rawHeight = getComputedStyle(document.documentElement)
    .getPropertyValue('--topbar-height')
    .trim();
  const pxMatch = rawHeight.match(/^(-?\d+(?:\.\d+)?)px$/i);
  const topbarHeight = pxMatch ? Number.parseFloat(pxMatch[1]) : 50;
  const offset = topbarHeight + 8;
  const rect = el.getBoundingClientRect();
  const containerRect = container.getBoundingClientRect();
  container.scrollTo({
    top: container.scrollTop + rect.top - containerRect.top - offset,
    behavior: scrollBehavior(),
  });
}
