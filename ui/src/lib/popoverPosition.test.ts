import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { keepPopoverInViewport, placePopover, POPOVER_RESIZED } from './popoverPosition';

const bounds = { minTop: 50, maxBottom: 792 }; // 800px viewport, 42px top bar, 8px margins
const GAP = 6;

describe('placePopover', () => {
  describe('over its highlight', () => {
    it('opens below the highlight instead of on it', () => {
      expect(placePopover(200, 250, GAP, bounds, 240)).toEqual({ top: 240, maxHeight: null, side: 'below' });
    });

    it('opens above it when only that fits', () => {
      // Below: 700 + 6 + 250 > 792. Above: box ends 6px over the highlight's top.
      expect(placePopover(660, 250, GAP, bounds, 700)).toEqual({ top: 660 - GAP - 250 - GAP, maxHeight: null, side: 'above' });
    });

    it('scrolls inside the roomier side when neither fits whole', () => {
      // Below: 426..792 is 366px; above: 50..294 is 244px.
      expect(placePopover(300, 500, GAP, bounds, 420)).toEqual({ top: 420, maxHeight: 792 - 426, side: 'below' });
      // Above: 50..494 is 444px; below: 606..792 is 186px.
      expect(placePopover(500, 600, GAP, bounds, 600)).toEqual({ top: 50 - GAP, maxHeight: 500 - GAP - 50, side: 'above' });
    });

    it('keeps the box above the visible bottom when the highlight is behind the keyboard', () => {
      const keyboard = { minTop: 50, maxBottom: 450 };
      // Ends at the visible bottom (450), not just above the hidden highlight (654).
      expect(placePopover(660, 250, GAP, keyboard, 700)).toEqual({ top: 450 - 250 - GAP, maxHeight: null, side: 'above' });
      // Too tall to fit whole: capped to the visible space above, not to 50..654.
      expect(placePopover(660, 420, GAP, keyboard, 700)).toEqual({ top: 50 - GAP, maxHeight: 400, side: 'above' });
    });

    it('keeps to the side it was on while following a scroll', () => {
      // Below no longer fits whole (546 + 300 > 792); above would. Placed below
      // so far: scroll inside the 246px left there.
      expect(placePopover(500, 300, GAP, bounds, 540, 'below')).toEqual({ top: 540, maxHeight: 792 - 546, side: 'below' });
      // With no side yet, the same layout opens above.
      expect(placePopover(500, 300, GAP, bounds, 540).side).toBe('above');
      // Placed above so far: stays above even where below fits whole.
      expect(placePopover(300, 200, GAP, bounds, 320, 'above')).toEqual({ top: 300 - GAP - 200 - GAP, maxHeight: null, side: 'above' });
    });

    it('changes side once the one it was on has too little room', () => {
      expect(placePopover(600, 300, GAP, bounds, 620, 'below').side).toBe('above');
    });

    it('stays beside it even when taller than the whole viewport', () => {
      expect(placePopover(300, 2000, GAP, bounds, 320)).toEqual({ top: 320, maxHeight: 792 - 326, side: 'below' });
    });

    it('covers it as before when neither side has room to read in', () => {
      const tight = { minTop: 50, maxBottom: 450 };
      expect(placePopover(230, 380, GAP, tight, 260)).toEqual(placePopover(230, 380, GAP, tight));
    });
  });

  it('keeps the preferred position when the popover fits below the anchor', () => {
    expect(placePopover(200, 250, GAP, bounds)).toEqual({ top: 200, maxHeight: null });
  });

  it('shifts up so a popover on the bottom line ends at the viewport bottom', () => {
    const p = placePopover(760, 250, GAP, bounds);
    expect(p.maxHeight).toBeNull();
    expect(p.top + GAP + 250).toBe(792);
  });

  it('handles an anchor below the visible area', () => {
    const p = placePopover(1200, 250, GAP, bounds);
    expect(p.top + GAP + 250).toBe(792);
  });

  it('never moves above the top bar', () => {
    const p = placePopover(10, 250, GAP, bounds);
    expect(p.top + GAP).toBe(50);
  });

  it('pins to the top and caps height when the viewport is too short', () => {
    // e.g. mobile with the on-screen keyboard open
    const short = { minTop: 50, maxBottom: 300 };
    expect(placePopover(280, 400, GAP, short)).toEqual({ top: 44, maxHeight: 250 });
  });

  it('fits exactly when height equals the available space', () => {
    expect(placePopover(700, 742, GAP, bounds)).toEqual({ top: 44, maxHeight: null });
  });

  it('caps to the available space on a very short viewport, so the bottom stays reachable', () => {
    // 160px viewport: 42px top bar + 8px margins leaves 50..152.
    const short = { minTop: 50, maxBottom: 152 };
    expect(placePopover(100, 400, GAP, short)).toEqual({ top: 44, maxHeight: 102 });
  });
});

describe('keepPopoverInViewport', () => {
  let node: HTMLElement;
  let popover: HTMLElement;
  let naturalHeight: number;
  let cappedAtMeasure: boolean[];

  beforeEach(() => {
    vi.stubGlobal('ResizeObserver', class { observe() {} disconnect() {} });
    vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) => { cb(0); return 1; });
    vi.stubGlobal('cancelAnimationFrame', () => {});
    vi.stubGlobal('innerHeight', 600);
    node = document.createElement('div');
    popover = document.createElement('div');
    popover.className = 'popover';
    const textarea = document.createElement('textarea');
    popover.appendChild(textarea);
    node.appendChild(popover);
    document.body.appendChild(node);
    naturalHeight = 200;
    cappedAtMeasure = [];
    Object.defineProperty(popover, 'scrollHeight', {
      configurable: true,
      get: () => {
        cappedAtMeasure.push('capped' in node.dataset);
        return naturalHeight;
      },
    });
  });

  afterEach(() => {
    node.remove();
    vi.unstubAllGlobals();
  });

  it('shifts up without capping when the popover fits', () => {
    const action = keepPopoverInViewport(node, { top: 500, bottom: null });
    expect(node.style.top).toBe(`${600 - 8 - 200}px`);
    expect('capped' in node.dataset).toBe(false);
    expect(node.style.getPropertyValue('--popover-max-height')).toBe('');
    action.destroy();
  });

  it('keeps the side while following one popover, and forgets it for a new one', () => {
    // innerHeight 600: 8..592 usable (no top bar or margin-top under jsdom).
    naturalHeight = 250;
    const action = keepPopoverInViewport(node, { top: 300, bottom: 320 });
    expect(node.style.top).toBe('320px'); // below: 320 + 250 <= 592
    // Below now has 592 - 400 = 192px, under the 240px minimum; above fits whole.
    action.update({ top: 380, bottom: 400 });
    expect(node.style.top).toBe(`${380 - 250}px`);
    // Back where below fits: following the same popover, it stays above.
    action.update({ top: 300, bottom: 320 });
    expect(node.style.top).toBe(`${300 - 250}px`);
    // Another thread swaps the popover element: placed afresh, below.
    const next = popover.cloneNode(true) as HTMLElement;
    Object.defineProperty(next, 'scrollHeight', { configurable: true, get: () => naturalHeight });
    popover.replaceWith(next);
    action.update({ top: 300, bottom: 320 });
    expect(node.style.top).toBe('320px');
    action.destroy();
  });

  it('tells the popover when its cap changes, and only then', () => {
    let fired = 0;
    popover.addEventListener(POPOVER_RESIZED, () => fired++);
    const action = keepPopoverInViewport(node, { top: 500, bottom: null });
    expect(fired).toBe(0);
    naturalHeight = 900;
    action.update({ top: 500, bottom: null });
    expect(fired).toBe(1);
    action.update({ top: 500, bottom: null });
    expect(fired).toBe(1);
    naturalHeight = 200;
    action.update({ top: 500, bottom: null });
    expect(fired).toBe(2);
    action.destroy();
  });

  it('caps when too tall and uncaps once the content fits again', () => {
    naturalHeight = 900;
    const action = keepPopoverInViewport(node, { top: 500, bottom: null });
    expect('capped' in node.dataset).toBe(true);
    expect(node.style.getPropertyValue('--popover-max-height')).toBe(`${600 - 16}px`);

    // Re-measuring while capped must lift the cap first, or a layout that
    // shrinks to fit the cap would report the capped height.
    action.update({ top: 500, bottom: null });
    expect(cappedAtMeasure.at(-1)).toBe(false);
    expect('capped' in node.dataset).toBe(true);

    naturalHeight = 200;
    action.update({ top: 500, bottom: null });
    expect('capped' in node.dataset).toBe(false);
    expect(node.style.getPropertyValue('--popover-max-height')).toBe('');
    action.destroy();
  });

  it('scrolls the focused field into view when the popover becomes capped', () => {
    const textarea = popover.querySelector('textarea')!;
    const scrollIntoView = vi.fn();
    textarea.scrollIntoView = scrollIntoView;
    textarea.focus();
    const action = keepPopoverInViewport(node, { top: 500, bottom: null });
    expect(scrollIntoView).not.toHaveBeenCalled();

    naturalHeight = 900;
    action.update({ top: 500, bottom: null });
    expect(scrollIntoView).toHaveBeenCalledTimes(1);
    expect(scrollIntoView).toHaveBeenCalledWith({ block: 'nearest' });

    // Same cap and same focus again: don't fight the user's scroll position.
    action.update({ top: 500, bottom: null });
    expect(scrollIntoView).toHaveBeenCalledTimes(1);

    // Focus moves to a new field while already capped (IdentityForm replacing
    // the reply box): reveal it, then leave it alone.
    const input = document.createElement('input');
    const inputScroll = vi.fn();
    input.scrollIntoView = inputScroll;
    popover.appendChild(input);
    input.focus();
    expect(inputScroll).toHaveBeenCalledTimes(1);
    action.update({ top: 500, bottom: null });
    expect(inputScroll).toHaveBeenCalledTimes(1);
    action.destroy();
  });
});

describe('keepPopoverInViewport scroll offsets', () => {
  afterEach(() => vi.unstubAllGlobals());

  it('restores scroll offsets clamped while the cap is lifted for measurement', () => {
    vi.stubGlobal('ResizeObserver', class { observe() {} disconnect() {} });
    vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) => { cb(0); return 1; });
    vi.stubGlobal('cancelAnimationFrame', () => {});
    vi.stubGlobal('innerHeight', 600);
    const node = document.createElement('div');
    const popover = document.createElement('div');
    popover.className = 'popover';
    const thread = document.createElement('div');
    popover.appendChild(thread);
    node.appendChild(popover);
    document.body.appendChild(node);
    // Simulate the browser clamping offsets when the uncapped layout is measured.
    Object.defineProperty(popover, 'scrollHeight', {
      configurable: true,
      get: () => {
        if (!('capped' in node.dataset)) { popover.scrollTop = 0; thread.scrollTop = 0; }
        return 900;
      },
    });

    const action = keepPopoverInViewport(node, { top: 500, bottom: null });
    expect('capped' in node.dataset).toBe(true);
    popover.scrollTop = 40;
    thread.scrollTop = 120;
    action.update({ top: 500, bottom: null });
    expect(popover.scrollTop).toBe(40);
    expect(thread.scrollTop).toBe(120);
    action.destroy();
    node.remove();
  });
});
