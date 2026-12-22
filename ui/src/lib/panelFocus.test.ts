import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { focusPanel, panelFocus } from './panelFocus';

let toggle: HTMLButtonElement;
let outside: HTMLButtonElement;
let panel: HTMLElement;

function keydown(target: EventTarget, key: string, init: KeyboardEventInit = {}) {
  const e = new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true, ...init });
  target.dispatchEvent(e);
  return e;
}

beforeEach(() => {
  document.body.innerHTML = `
    <button id="toggle" data-panel-toggle="review">review</button>
    <button id="outside">elsewhere</button>
    <aside id="panel">
      <span>Comments</span>
      <button id="first">show resolved</button>
      <button id="current" aria-current="true">current</button>
    </aside>`;
  toggle = document.getElementById('toggle') as HTMLButtonElement;
  outside = document.getElementById('outside') as HTMLButtonElement;
  panel = document.getElementById('panel')!;
});

afterEach(() => {
  document.body.innerHTML = '';
});

describe('focusPanel', () => {
  it('does nothing when the panel is not rendered', () => {
    expect(focusPanel('review')).toBe(false);
  });

  it('prefers the current item', () => {
    const action = panelFocus(panel, { name: 'review', close: () => {} });
    expect(focusPanel('review')).toBe(true);
    expect(document.activeElement?.id).toBe('current');
    action.destroy();
  });

  it('falls back to the first control', () => {
    document.getElementById('current')!.remove();
    const action = panelFocus(panel, { name: 'review', close: () => {} });
    focusPanel('review');
    expect(document.activeElement?.id).toBe('first');
    action.destroy();
  });

  it('skips disabled controls', () => {
    document.getElementById('current')!.remove();
    (document.getElementById('first') as HTMLButtonElement).disabled = true;
    const later = document.createElement('button');
    later.id = 'later';
    panel.append(later);
    const action = panelFocus(panel, { name: 'review', close: () => {} });
    focusPanel('review');
    expect(document.activeElement?.id).toBe('later');
    action.destroy();
  });

  it('focuses the panel itself when it has no controls', () => {
    panel.innerHTML = '<p>No comments</p>';
    const action = panelFocus(panel, { name: 'review', close: () => {} });
    focusPanel('review');
    expect(document.activeElement).toBe(panel);
    expect(panel.tabIndex).toBe(-1);
    action.destroy();
  });
});

describe('panelFocus', () => {
  it('closes on Escape from inside the panel', () => {
    const close = vi.fn();
    const action = panelFocus(panel, { name: 'review', close });
    const e = keydown(document.getElementById('first')!, 'Escape');
    expect(close).toHaveBeenCalledOnce();
    expect(e.defaultPrevented).toBe(true);
    action.destroy();
  });

  it('ignores Escape already handled, while composing, or from outside', () => {
    const close = vi.fn();
    const action = panelFocus(panel, { name: 'review', close });
    const inner = document.getElementById('first')!;
    inner.addEventListener('keydown', e => e.preventDefault(), { once: true });
    keydown(inner, 'Escape');
    keydown(inner, 'Escape', { isComposing: true });
    keydown(outside, 'Escape');
    keydown(inner, 'Enter');
    expect(close).not.toHaveBeenCalled();
    action.destroy();
  });

  it('returns focus to the toggle when it closes with focus inside', () => {
    const action = panelFocus(panel, { name: 'review', close: () => {} });
    document.getElementById('first')!.focus();
    action.destroy();
    panel.remove();
    expect(document.activeElement).toBe(toggle);
  });

  it('leaves focus alone when the user moved it elsewhere first', () => {
    const action = panelFocus(panel, { name: 'review', close: () => {} });
    document.getElementById('first')!.focus();
    outside.focus();
    action.destroy();
    expect(document.activeElement).toBe(outside);
  });

  it('leaves focus alone when focus never entered the panel', () => {
    outside.focus();
    const action = panelFocus(panel, { name: 'review', close: () => {} });
    action.destroy();
    expect(document.activeElement).toBe(outside);
  });

  it('leaves focus alone after a press outside the panel drops it to body', () => {
    const action = panelFocus(panel, { name: 'review', close: () => {} });
    const first = document.getElementById('first')!;
    first.focus();
    // Clicking plain document text: focus goes to body with no focusin.
    document.body.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true }));
    first.blur();
    action.destroy();
    expect(document.activeElement).toBe(document.body);
  });

  it('returns focus to the toggle when the focused element inside was removed', () => {
    const action = panelFocus(panel, { name: 'review', close: () => {} });
    const first = document.getElementById('first')!;
    first.focus();
    first.remove();
    expect(document.activeElement).toBe(document.body);
    action.destroy();
    expect(document.activeElement).toBe(toggle);
  });

  it('a press inside the panel keeps it counted as focused', () => {
    const action = panelFocus(panel, { name: 'review', close: () => {} });
    const first = document.getElementById('first')!;
    first.focus();
    first.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true }));
    action.destroy();
    expect(document.activeElement).toBe(toggle);
  });

  it('returns focus to the toggle when an outside press left focus inside', () => {
    const action = panelFocus(panel, { name: 'review', close: () => {} });
    document.getElementById('first')!.focus();
    // A press outside that doesn't move focus (cancelled, or on a non-focusable
    // target that prevents default).
    document.body.dispatchEvent(new MouseEvent('pointerdown', { bubbles: true }));
    expect(document.activeElement?.id).toBe('first');
    action.destroy();
    expect(document.activeElement).toBe(toggle);
  });

  it('returns focus to the toggle when its backdrop closes the panel from the keyboard', () => {
    const backdrop = document.createElement('button');
    backdrop.dataset.panelBackdrop = 'review';
    document.body.append(backdrop);
    const action = panelFocus(panel, { name: 'review', close: () => {} });
    document.getElementById('first')!.focus();
    // Tab past the last item onto the backdrop, then Enter: both are removed.
    backdrop.focus();
    backdrop.remove();
    action.destroy();
    panel.remove();
    expect(document.activeElement).toBe(toggle);
  });

  it("does not treat another panel's backdrop as inside", () => {
    const other = document.createElement('button');
    other.dataset.panelBackdrop = 'history';
    document.body.append(other);
    const action = panelFocus(panel, { name: 'review', close: () => {} });
    document.getElementById('first')!.focus();
    other.focus();
    action.destroy();
    expect(document.activeElement).toBe(other);
  });

  it('closes on Escape from its backdrop, not from another panel\'s', () => {
    const close = vi.fn();
    const mine = document.createElement('button');
    mine.dataset.panelBackdrop = 'review';
    const other = document.createElement('button');
    other.dataset.panelBackdrop = 'history';
    document.body.append(mine, other);
    const action = panelFocus(panel, { name: 'review', close });
    keydown(other, 'Escape');
    expect(close).not.toHaveBeenCalled();
    keydown(mine, 'Escape');
    expect(close).toHaveBeenCalledOnce();
    action.destroy();
  });

  it('stops listening once destroyed', () => {
    const close = vi.fn();
    const action = panelFocus(panel, { name: 'review', close });
    action.destroy();
    keydown(document.getElementById('first')!, 'Escape');
    expect(close).not.toHaveBeenCalled();
  });
});
