import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { writable } from 'svelte/store';
import { tick } from 'svelte';
import { glideOnChange, GLIDE_MS } from './columnGlide';

function setReducedMotion(reduce: boolean) {
  window.matchMedia = vi.fn().mockImplementation((query: string) => ({
    matches: reduce && query.includes('reduce'),
    media: query,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
  })) as unknown as typeof window.matchMedia;
}

function makeEl() {
  const el = document.createElement('div');
  document.body.appendChild(el);
  let left = 100;
  el.getBoundingClientRect = () => ({ left } as DOMRect);
  const cancel = vi.fn();
  const animate = vi.fn().mockReturnValue({ cancel });
  (el as unknown as { animate: unknown }).animate = animate;
  return { el, animate, cancel, moveTo: (x: number) => { left = x; } };
}

describe('glideOnChange', () => {
  beforeEach(() => setReducedMotion(false));
  afterEach(() => { document.body.innerHTML = ''; });

  it('does not animate on initial subscribe', async () => {
    const { el, animate } = makeEl();
    glideOnChange(el, [writable(false)]);
    await tick();
    expect(animate).not.toHaveBeenCalled();
  });

  it('animates from the old position to the new one', async () => {
    const { el, animate, moveTo } = makeEl();
    const panel = writable(false);
    glideOnChange(el, [panel]);
    panel.set(true);
    moveTo(-48); // the new layout, applied before tick() resolves
    await tick();
    expect(animate).toHaveBeenCalledOnce();
    const [frames, opts] = animate.mock.calls[0];
    expect(frames[0]).toEqual({ transform: 'translateX(148px)' });
    expect(opts.duration).toBe(GLIDE_MS);
  });

  it('measures the start position once when a second trigger follows a flush', async () => {
    const { el, animate, moveTo } = makeEl();
    const a = writable(false);
    const b = writable(true);
    glideOnChange(el, [a, b]);
    a.set(true);
    moveTo(-48); // layout flushed before the follow-up write
    b.set(false); // e.g. an $effect closing a conflicting drawer
    await tick();
    expect(animate).toHaveBeenCalledOnce();
    expect(animate.mock.calls[0][0][0]).toEqual({ transform: 'translateX(148px)' });
  });

  it('coalesces triggers that arrive before the layout flushes into one glide', async () => {
    const { el, animate, moveTo } = makeEl();
    const a = writable(false);
    const b = writable(false);
    glideOnChange(el, [a, b]);
    a.set(true);
    b.set(true);
    moveTo(-48);
    await tick();
    expect(animate).toHaveBeenCalledOnce();
    expect(animate.mock.calls[0][0][0]).toEqual({ transform: 'translateX(148px)' });
  });

  it('skips the animation when the column does not move', async () => {
    const { el, animate } = makeEl();
    const panel = writable(false);
    glideOnChange(el, [panel]);
    panel.set(true);
    await tick();
    expect(animate).not.toHaveBeenCalled();
  });

  it('skips the animation under prefers-reduced-motion', async () => {
    setReducedMotion(true);
    const { el, animate, moveTo } = makeEl();
    const panel = writable(false);
    glideOnChange(el, [panel]);
    panel.set(true);
    moveTo(0);
    await tick();
    expect(animate).not.toHaveBeenCalled();
  });

  it('stops listening and cancels a running glide on destroy', async () => {
    const { el, animate, cancel, moveTo } = makeEl();
    const panel = writable(false);
    const action = glideOnChange(el, [panel]);
    panel.set(true);
    moveTo(0);
    await tick();
    action.destroy();
    expect(cancel).toHaveBeenCalled();
    panel.set(false);
    moveTo(100);
    await tick();
    expect(animate).toHaveBeenCalledOnce();
  });
});
