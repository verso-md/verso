import { describe, expect, it } from 'vitest';
import { activeHeadingAt, readingLine, scrollToKeepInView } from './outlineTracking';

const view = { top: 50, bottom: 850, atEnd: false }; // 800px tall: reading line at 250

describe('readingLine', () => {
  it('sits a quarter of the way down a tall view', () => {
    expect(readingLine(view)).toBe(250);
  });

  it('never sits closer than 96px to the top', () => {
    expect(readingLine({ top: 0, bottom: 200 })).toBe(96);
  });
});

describe('activeHeadingAt', () => {
  it('is the last heading above the reading line', () => {
    const headings = [
      { id: 'a', top: -900 },
      { id: 'b', top: 120 },
      { id: 'c', top: 600 },
    ];
    expect(activeHeadingAt(headings, view)).toBe('b');
  });

  it('keeps the section active while reading a long stretch with no heading on screen', () => {
    const headings = [
      { id: 'a', top: -4000 },
      { id: 'b', top: -1500 },
      { id: 'c', top: 2400 },
    ];
    expect(activeHeadingAt(headings, view)).toBe('b');
  });

  it('does not jump to a heading that is only peeking in at the bottom', () => {
    const headings = [
      { id: 'a', top: -300 },
      { id: 'b', top: 800 },
    ];
    expect(activeHeadingAt(headings, view)).toBe('a');
  });

  it('is the first heading before any reaches the line, if on screen', () => {
    expect(activeHeadingAt([{ id: 'a', top: 400 }, { id: 'b', top: 1200 }], view)).toBe('a');
    expect(activeHeadingAt([{ id: 'a', top: 1200 }], view)).toBeNull();
  });

  it('is the last heading on screen at the end of the document', () => {
    const headings = [
      { id: 'a', top: -300 },
      { id: 'b', top: 200 },
      { id: 'c', top: 700 },
    ];
    expect(activeHeadingAt(headings, { ...view, atEnd: true })).toBe('c');
  });

  it('is null with no headings', () => {
    expect(activeHeadingAt([], view)).toBeNull();
  });
});

describe('scrollToKeepInView', () => {
  it('leaves an item already in view alone', () => {
    expect(scrollToKeepInView(100, 120, 0, 400)).toBeNull();
  });

  it('scrolls up to an item above the view, with a margin', () => {
    expect(scrollToKeepInView(100, 120, 300, 400)).toBe(76);
  });

  it('scrolls down to an item below the view, with a margin', () => {
    expect(scrollToKeepInView(500, 520, 0, 400)).toBe(144);
  });

  it('never scrolls above the top', () => {
    expect(scrollToKeepInView(10, 30, 100, 400)).toBe(0);
  });
});
