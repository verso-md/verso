// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { onAnyOpened, popoverBehavior, popoverPlacementX, popoverTabTarget, untilDone } from './popover';

const popoverLeft = (input: Parameters<typeof popoverPlacementX>[0]) => popoverPlacementX(input).left;

function pointer(type: string, target: EventTarget, init: { pointerType?: string; button?: number } = {}) {
  // jsdom has no PointerEvent; a MouseEvent with pointerType attached is enough here.
  const e = new MouseEvent(type, { bubbles: true, cancelable: true, button: init.button ?? 0 });
  Object.defineProperty(e, 'pointerType', { value: init.pointerType ?? 'mouse' });
  target.dispatchEvent(e);
  return e;
}

describe('popoverBehavior', () => {
  let dialog: HTMLElement;
  let inner: HTMLButtonElement;
  let outside: HTMLButtonElement;
  let highlight: HTMLElement;
  const onDismiss = vi.fn();
  const onEscape = vi.fn();

  beforeEach(() => {
    document.body.innerHTML = `
      <mark id="hl">text</mark>
      <button id="outside">panel</button>
      <div id="dialog" tabindex="-1"><button id="inner">ok</button></div>`;
    dialog = document.getElementById('dialog')!;
    inner = document.getElementById('inner') as HTMLButtonElement;
    outside = document.getElementById('outside') as HTMLButtonElement;
    highlight = document.getElementById('hl')!;
    highlight.tabIndex = -1;
    onDismiss.mockReset();
    onEscape.mockReset();
  });

  afterEach(() => {
    document.body.innerHTML = '';
  });

  function mount() {
    return popoverBehavior(dialog, { onDismiss, onEscape, returnFocus: () => highlight });
  }

  it('focuses the dialog on open', () => {
    const a = mount();
    expect(document.activeElement).toBe(dialog);
    a.destroy();
  });

  it('calls onEscape on Escape, but not while composing or if already handled', () => {
    const a = mount();
    window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', cancelable: true }));
    expect(onEscape).toHaveBeenCalledTimes(1);
    window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', isComposing: true }));
    const handled = new KeyboardEvent('keydown', { key: 'Escape', cancelable: true });
    handled.preventDefault();
    window.dispatchEvent(handled);
    expect(onEscape).toHaveBeenCalledTimes(1);
    a.destroy();
  });

  it('dismisses on an outside mouse press without blocking the press', () => {
    const a = mount();
    const clicked = vi.fn();
    outside.addEventListener('pointerdown', clicked);
    const e = pointer('pointerdown', outside);
    expect(onDismiss).toHaveBeenCalledTimes(1);
    expect(clicked).toHaveBeenCalledTimes(1);
    expect(e.defaultPrevented).toBe(false);
    a.destroy();
  });

  it('ignores presses inside the dialog and non-primary buttons', () => {
    const a = mount();
    pointer('pointerdown', inner);
    pointer('pointerdown', outside, { button: 2 });
    expect(onDismiss).not.toHaveBeenCalled();
    a.destroy();
  });

  it('dismisses on a touch tap, not on a touch the browser turns into a scroll', () => {
    const a = mount();
    pointer('pointerdown', outside, { pointerType: 'touch' });
    expect(onDismiss).not.toHaveBeenCalled();
    pointer('pointercancel', outside, { pointerType: 'touch' });
    pointer('pointerup', outside, { pointerType: 'touch' });
    expect(onDismiss).not.toHaveBeenCalled();
    pointer('pointerdown', outside, { pointerType: 'touch' });
    pointer('pointerup', outside, { pointerType: 'touch' });
    expect(onDismiss).toHaveBeenCalledTimes(1);
    a.destroy();
  });

  it('returns focus to the highlight when closed with focus inside', () => {
    const a = mount();
    inner.focus();
    a.destroy();
    expect(document.activeElement).toBe(highlight);
  });

  it('falls back to the element focused before opening', () => {
    outside.focus();
    const a = popoverBehavior(dialog, { onDismiss, onEscape, returnFocus: () => null });
    a.destroy();
    expect(document.activeElement).toBe(outside);
  });

  it('does not move focus back after an outside press', () => {
    const a = mount();
    pointer('pointerdown', outside);
    a.destroy();
    expect(document.activeElement).not.toBe(highlight);
  });

  it('does not steal focus the user moved elsewhere', () => {
    const a = mount();
    outside.focus();
    a.destroy();
    expect(document.activeElement).toBe(outside);
  });

  it('stops listening once destroyed', () => {
    const a = mount();
    a.destroy();
    pointer('pointerdown', outside);
    window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', cancelable: true }));
    expect(onDismiss).not.toHaveBeenCalled();
    expect(onEscape).not.toHaveBeenCalled();
  });
});

describe('popoverLeft', () => {
  // 1440px viewport, 720px column centered with 24px padding: prose ends at 1056.
  it('sits in the right margin when there is room', () => {
    expect(popoverLeft({ highlightRight: 500, columnRight: 1056, boundsRight: 1440, viewportWidth: 1440 })).toBe(1068);
  });

  it('clears a highlight that runs past the column (wide table or code block)', () => {
    expect(popoverLeft({ highlightRight: 1070, columnRight: 1056, boundsRight: 1440, viewportWidth: 1440 })).toBe(1082);
  });

  it('opens beside the highlight when the margin is too narrow', () => {
    // 1024px viewport: column 152..872, margin too small for 320px.
    expect(popoverLeft({ highlightRight: 400, columnRight: 848, boundsRight: 1024, viewportWidth: 1024 })).toBe(412);
  });

  it('respects a docked side panel', () => {
    // A 320px panel on the right leaves the content area ending at 1120.
    expect(popoverLeft({ highlightRight: 500, columnRight: 1056, boundsRight: 1120, viewportWidth: 1440 })).toBe(512);
  });

  it('keeps the fallback clear of a docked side panel', () => {
    // Content area ends at 1120: 1120 - 320 - 16 = 784, not 1012 (which would reach 1332).
    expect(popoverLeft({ highlightRight: 1000, columnRight: 1056, boundsRight: 1120, viewportWidth: 1440 })).toBe(784);
  });

  it('clamps to the viewport on a phone', () => {
    // 390px: no margin, so the 320px popover is pushed in from the right edge.
    expect(popoverLeft({ highlightRight: 300, columnRight: 374, boundsRight: 390, viewportWidth: 390 })).toBe(54);
  });

  it('falls back to the highlight when the column is unknown', () => {
    expect(popoverLeft({ highlightRight: 500, columnRight: null, boundsRight: 1440, viewportWidth: 1440 })).toBe(512);
  });
});

describe('popoverPlacementX width', () => {
  it('is 320px when the content area has room', () => {
    expect(popoverPlacementX({ highlightRight: 500, columnRight: 1056, boundsRight: 1440, viewportWidth: 1440 }).width).toBe(320);
  });

  it('narrows to fit a content area squeezed by docked panels', () => {
    // Outline docked on the left (260px) and a panel on the right: 260..560 leaves 268px.
    const p = popoverPlacementX({ highlightRight: 400, columnRight: 540, boundsLeft: 260, boundsRight: 560, viewportWidth: 1000 });
    expect(p.width).toBe(268);
    expect(p.left).toBe(276);
    expect(p.left + p.width).toBeLessThanOrEqual(560 - 16);
  });

  it('keeps a usable minimum width when the content area is too narrow, staying in the viewport', () => {
    // 800px viewport with history and review docked at 300px each: content area is 200px.
    const p = popoverPlacementX({ highlightRight: 150, columnRight: 180, boundsRight: 200, viewportWidth: 800 });
    expect(p.width).toBe(240);
    expect(p.left).toBe(16);
  });

  it('stays clear of a docked outline on the left', () => {
    // Content area 260..1000; a highlight near its left edge on a narrow layout.
    const p = popoverPlacementX({ highlightRight: 270, columnRight: 990, boundsLeft: 260, boundsRight: 1000, viewportWidth: 1000 });
    expect(p.left).toBeGreaterThanOrEqual(276);
  });

  it('is capped by the viewport on a phone', () => {
    expect(popoverPlacementX({ highlightRight: 300, columnRight: 374, boundsRight: 390, viewportWidth: 390 }).width).toBe(320);
    expect(popoverPlacementX({ highlightRight: 300, columnRight: 330, boundsRight: 340, viewportWidth: 340 }).width).toBe(308);
  });
});

describe('popoverBehavior: one popover replaced by another', () => {
  beforeEach(() => {
    document.body.innerHTML = `
      <mark id="hl-a" tabindex="-1">a</mark><mark id="hl-b" tabindex="-1">b</mark>
      <div id="a" tabindex="-1"><button id="a-btn">a</button></div>
      <div id="b" tabindex="-1"></div>`;
  });

  const opts = (id: string) => ({ onDismiss: () => {}, onEscape: () => {}, returnFocus: () => document.getElementById(id) });

  it('leaves focus in the new popover when it mounts before the old one is destroyed', () => {
    const a = popoverBehavior(document.getElementById('a')!, opts('hl-a'));
    document.getElementById('a-btn')!.focus();
    const b = popoverBehavior(document.getElementById('b')!, opts('hl-b'));
    a.destroy();
    expect(document.activeElement?.id).toBe('b');
    b.destroy();
  });

  it('leaves focus in the new popover when the old one is destroyed first', () => {
    const a = popoverBehavior(document.getElementById('a')!, opts('hl-a'));
    a.destroy(); // focus goes back to the old highlight...
    expect(document.activeElement?.id).toBe('hl-a');
    const b = popoverBehavior(document.getElementById('b')!, opts('hl-b'));
    expect(document.activeElement?.id).toBe('b'); // ...then the new popover takes it
    b.destroy();
  });
});

describe('popoverBehavior: scrollbar presses', () => {
  it('does not dismiss when the press lands on a scroll container\'s scrollbar', () => {
    document.body.innerHTML = `<div id="scroller"></div><div id="dialog" tabindex="-1"></div>`;
    const scroller = document.getElementById('scroller')!;
    // jsdom has no layout: fake a 1000px box with a 15px vertical scrollbar.
    Object.defineProperty(scroller, 'clientWidth', { value: 985 });
    Object.defineProperty(scroller, 'offsetWidth', { value: 1000 });
    const onDismiss = vi.fn();
    const a = popoverBehavior(document.getElementById('dialog')!, { onDismiss, onEscape: () => {} });
    const press = (offsetX: number) => {
      const e = new MouseEvent('pointerdown', { bubbles: true, button: 0 });
      Object.defineProperty(e, 'pointerType', { value: 'mouse' });
      Object.defineProperty(e, 'offsetX', { value: offsetX });
      scroller.dispatchEvent(e);
    };
    press(990);
    expect(onDismiss).not.toHaveBeenCalled();
    press(500);
    expect(onDismiss).toHaveBeenCalledTimes(1);
    a.destroy();
  });
});

describe('onAnyOpened', () => {
  it('fires when a store opens, not for its value at subscription or on close', async () => {
    const { writable } = await import('svelte/store');
    const outline = writable(true);
    const history = writable(false);
    const onOpen = vi.fn();
    const stop = onAnyOpened([outline, history], onOpen);
    expect(onOpen).not.toHaveBeenCalled(); // outline was already open
    outline.set(false);
    expect(onOpen).not.toHaveBeenCalled();
    history.set(true);
    expect(onOpen).toHaveBeenCalledTimes(1);
    history.set(true); // no change
    outline.set(true);
    expect(onOpen).toHaveBeenCalledTimes(2);
    stop();
    history.set(false);
    history.set(true);
    expect(onOpen).toHaveBeenCalledTimes(2);
  });
});

describe('untilDone', () => {
  it('retries until the attempt succeeds, then stops', () => {
    const results = [false, true, true];
    const attempt = vi.fn(() => results.shift()!);
    const run = untilDone(attempt);
    run(); run(); run(); run();
    expect(attempt).toHaveBeenCalledTimes(2);
  });
});

describe('popoverBehavior: tab order as if the dialog followed its highlight', () => {
  let action: { destroy: () => void } | null = null;

  function tab(shift = false) {
    const e = new KeyboardEvent('keydown', { key: 'Tab', shiftKey: shift, bubbles: true, cancelable: true });
    document.activeElement!.dispatchEvent(e);
    return e;
  }
  const focused = () => document.activeElement?.id;

  beforeEach(() => {
    // Like the app: the dialog is at the end of the document column, and the
    // side panel comes after it.
    document.body.innerHTML = `
      <button id="before">before</button>
      <main>
        <p><mark id="hl" tabindex="0">text</mark> <mark id="next" tabindex="0">more</mark> <a id="last" href="#">last</a></p>
        <div id="dialog" tabindex="-1"><button id="a">a</button><button id="b">b</button></div>
      </main>
      <aside><button id="panel">panel</button></aside>`;
    const hl = document.getElementById('hl')!;
    action = popoverBehavior(document.getElementById('dialog')!, {
      onDismiss: () => {}, onEscape: () => {}, returnFocus: () => hl,
    });
  });

  afterEach(() => {
    action?.destroy();
    action = null;
  });

  it('Shift+Tab from the dialog or its first control goes to the highlight', () => {
    expect(focused()).toBe('dialog');
    expect(tab(true).defaultPrevented).toBe(true);
    expect(focused()).toBe('hl');
    document.getElementById('a')!.focus();
    tab(true);
    expect(focused()).toBe('hl');
  });

  it('Tab from the highlight enters the dialog', () => {
    document.getElementById('hl')!.focus();
    tab();
    expect(focused()).toBe('a');
  });

  it('steps from a focused explanation (tabindex=-1) by where it sits in the dialog', () => {
    // After a refused accept the popover focuses its error, which isn't a tab stop.
    const dialog = document.getElementById('dialog')!;
    dialog.insertAdjacentHTML('beforeend', '<div id="err" tabindex="-1">refused</div>');
    document.getElementById('err')!.focus();
    expect(tab().defaultPrevented).toBe(true);
    expect(focused()).toBe('next');
    // Back to the last control, and between controls to its neighbors:
    // the same as native order, so the handler leaves these to the browser.
    const err = document.getElementById('err')!;
    const hl = document.getElementById('hl')!;
    const id = (el: HTMLElement | undefined) => el?.id;
    expect(id(popoverTabTarget(dialog, hl, err, true))).toBe('b');
    document.getElementById('a')!.insertAdjacentElement('afterend', err);
    expect(id(popoverTabTarget(dialog, hl, err, false))).toBe('b');
    expect(id(popoverTabTarget(dialog, hl, err, true))).toBe('a');
  });

  it('Tab from the last control goes to what follows the highlight', () => {
    document.getElementById('b')!.focus();
    expect(tab().defaultPrevented).toBe(true);
    expect(focused()).toBe('next');
  });

  it('Shift+Tab from the stop after the highlight goes into the dialog', () => {
    document.getElementById('next')!.focus();
    expect(tab(true).defaultPrevented).toBe(true);
    expect(focused()).toBe('b');
  });

  it('Shift+Tab from a link after the highlight also goes into the dialog', () => {
    // Make the link the stop right after the highlight.
    document.getElementById('next')!.remove();
    document.getElementById('last')!.focus();
    tab(true);
    expect(focused()).toBe('b');
  });

  it('Tab past the end of the document skips the dialog to reach the panel', () => {
    document.getElementById('last')!.focus();
    expect(tab().defaultPrevented).toBe(true);
    expect(focused()).toBe('panel');
  });

  it('Shift+Tab from the panel skips the dialog back into the document', () => {
    document.getElementById('panel')!.focus();
    tab(true);
    expect(focused()).toBe('last');
  });

  it('leaves Tab between controls inside the dialog, and elsewhere, to the browser', () => {
    document.getElementById('a')!.focus();
    expect(tab().defaultPrevented).toBe(false);
    document.getElementById('b')!.focus();
    expect(tab(true).defaultPrevented).toBe(false);
    document.getElementById('before')!.focus();
    expect(tab().defaultPrevented).toBe(false);
  });
});

describe('popoverBehavior: tabAnchor for a split highlight', () => {
  it('orders by the tab stop while Escape-return uses the clicked fragment', () => {
    document.body.innerHTML = `
      <p><mark id="first" tabindex="0">one</mark></p>
      <p><mark id="frag" tabindex="-1">two</mark> <a id="after" href="#">after</a></p>
      <div id="dialog" tabindex="-1"><button id="a">a</button></div>
      <button id="panel">panel</button>`;
    const frag = document.getElementById('frag')!;
    const first = document.getElementById('first')!;
    const action = popoverBehavior(document.getElementById('dialog')!, {
      onDismiss: () => {}, onEscape: () => {}, returnFocus: () => frag, tabAnchor: () => first,
    });
    const e = new KeyboardEvent('keydown', { key: 'Tab', shiftKey: true, bubbles: true, cancelable: true });
    document.activeElement!.dispatchEvent(e);
    expect(e.defaultPrevented).toBe(true);
    expect(document.activeElement?.id).toBe('first');
    // Back into the dialog, then close it: focus returns to the clicked fragment.
    document.getElementById('a')!.focus();
    action.destroy();
    expect(document.activeElement?.id).toBe('frag');
  });
});

describe('popoverTabTarget', () => {
  it('leaves the end of the page to the browser', () => {
    document.body.innerHTML = `<mark id="hl" tabindex="0">x</mark><div id="pop"><button id="in">in</button></div>`;
    const hl = document.getElementById('hl')!;
    const pop = document.getElementById('pop')!;
    expect(popoverTabTarget(pop, hl, document.getElementById('in')!, false)).toBeUndefined();
  });
});
