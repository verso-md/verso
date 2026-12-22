import { afterEach, describe, expect, it } from 'vitest';
import { isTapOutsideComposer, touchSelectionAction } from './touchSelection';

describe('touchSelectionAction', () => {
  it('keeps an open composer when the selection collapses without focus in the tooltip', () => {
    expect(touchSelectionAction({ hasSelection: false, composerOpen: true, focusInTooltip: false })).toBe('keep');
  });

  it('keeps the tooltip while focus is inside it', () => {
    expect(touchSelectionAction({ hasSelection: false, composerOpen: false, focusInTooltip: true })).toBe('keep');
  });

  it('dismisses the button tooltip when the selection collapses', () => {
    expect(touchSelectionAction({ hasSelection: false, composerOpen: false, focusInTooltip: false })).toBe('dismiss');
  });

  it('shows the tooltip for a fresh selection even while a composer is open', () => {
    expect(touchSelectionAction({ hasSelection: true, composerOpen: true, focusInTooltip: false })).toBe('show');
    expect(touchSelectionAction({ hasSelection: true, composerOpen: false, focusInTooltip: false })).toBe('show');
  });
});

describe('isTapOutsideComposer', () => {
  afterEach(() => {
    document.body.replaceChildren();
  });

  function tooltipChild(): HTMLElement {
    const tooltip = document.createElement('div');
    tooltip.className = 'tooltip';
    const input = document.createElement('input');
    tooltip.appendChild(input);
    document.body.appendChild(tooltip);
    return input;
  }

  it('is false when no composer is open', () => {
    expect(isTapOutsideComposer(false, document.body)).toBe(false);
  });

  it('is false for taps inside the tooltip', () => {
    expect(isTapOutsideComposer(true, tooltipChild())).toBe(false);
  });

  it('is true for taps elsewhere in the document', () => {
    const p = document.createElement('p');
    document.body.appendChild(p);
    expect(isTapOutsideComposer(true, p)).toBe(true);
  });

  it('treats a null target as outside', () => {
    expect(isTapOutsideComposer(true, null)).toBe(true);
  });
});
