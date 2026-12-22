import { tick } from 'svelte';
import type { Readable } from 'svelte/store';

export const GLIDE_MS = 150;

/**
 * Svelte action: when any of `triggers` changes (e.g. a side panel opens or
 * closes), animate `el` from where it was on screen to where the new layout
 * puts it (FLIP). Layout itself is pure CSS; this only smooths the jump.
 *
 * Store subscribers run synchronously on `set()`, before Svelte flushes the
 * DOM, so the "before" rect is measured against the old layout. The new
 * layout is measured after `tick()`.
 *
 * No animation under `prefers-reduced-motion: reduce`, or when the element
 * doesn't move (wide viewports, mobile overlay drawers).
 */
export function glideOnChange(el: HTMLElement, triggers: Readable<unknown>[]) {
  const reduceMotion = window.matchMedia('(prefers-reduced-motion: reduce)');
  let anim: Animation | null = null;
  let generation = 0;
  // Position measured by the first trigger of a batch. A later trigger in
  // the same batch can arrive after Svelte has already flushed the new
  // layout (e.g. a store written from an $effect to close a conflicting
  // drawer), so only the first measurement reflects the old layout.
  let pendingBefore: number | null = null;

  async function onTrigger() {
    if (reduceMotion.matches || typeof el.animate !== 'function') return;
    // Includes any in-flight glide's transform, so a rapid second toggle
    // starts from where the column visibly is.
    if (pendingBefore === null) pendingBefore = el.getBoundingClientRect().left;
    const gen = ++generation;
    await tick();
    // A newer trigger owns the batch (and pendingBefore) now.
    if (gen !== generation) return;
    if (!el.isConnected) {
      pendingBefore = null;
      return;
    }
    const before = pendingBefore;
    pendingBefore = null;
    anim?.cancel();
    anim = null;
    const dx = before - el.getBoundingClientRect().left;
    if (Math.abs(dx) < 1) return;
    anim = el.animate(
      [{ transform: `translateX(${dx}px)` }, { transform: 'translateX(0)' }],
      { duration: GLIDE_MS, easing: 'ease-out' },
    );
  }

  const unsubs = triggers.map((store) => {
    let initial = true;
    return store.subscribe(() => {
      if (initial) { initial = false; return; }
      void onTrigger();
    });
  });

  return {
    destroy() {
      generation++;
      pendingBefore = null;
      unsubs.forEach((u) => u());
      anim?.cancel();
    },
  };
}
