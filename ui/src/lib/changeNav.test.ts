// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { closedDetails, collectChanges, hasLeftChange, stepChange } from './changeNav';
import { lineDiff } from './diff';
import { renderProseDiff } from './proseDiff';

function changes(html: string): string[] {
  const root = document.createElement('div');
  root.innerHTML = html;
  return collectChanges(root).map(run => run.map(el => el.textContent).join('|'));
}

const prose = (before: string, after: string) => changes(renderProseDiff(before, after)!.html);

describe('collectChanges', () => {
  it('finds nothing when nothing changed', () => {
    expect(prose('Same text.\n', 'Same text.\n')).toEqual([]);
  });

  it('treats a replaced word as one change', () => {
    expect(prose('The quick brown fox jumps.\n', 'The quick red fox jumps.\n')).toEqual(['brown|red']);
  });

  it('separates changes with unchanged words between them', () => {
    expect(prose(
      'The quick brown fox jumps over the lazy dog today.\n',
      'The quick red fox jumps over the lazy cat today.\n',
    )).toEqual(['brown|red', 'dog|cat']);
  });

  it('treats consecutive added paragraphs as one change', () => {
    expect(prose('Start.\n\nEnd.\n', 'Start.\n\nOne.\n\nTwo.\n\nEnd.\n')).toEqual(['One.|Two.']);
  });

  it('separates added blocks with an unchanged block between them', () => {
    expect(prose('Middle.\n', 'One.\n\nMiddle.\n\nTwo.\n')).toEqual(['One.', 'Two.']);
  });

  it('finds added list items', () => {
    expect(prose('- a\n- b\n', '- a\n- new\n- b\n- last\n')).toEqual(['new', 'last']);
  });

  it('finds formatting-only changes', () => {
    expect(prose('Some plain words.\n', 'Some *plain* words.\n')).toHaveLength(1);
  });

  it('separates changes on either side of an unchanged image', () => {
    expect(changes('<ins class="diff-ins">a</ins><img><ins class="diff-ins">b</ins>')).toEqual(['a', 'b']);
  });

  it('finds changed cells and added rows in a table', () => {
    const table = (...rows: string[]) => ['| A | B |', '| - | - |', ...rows, ''].join('\n');
    expect(prose(
      table('| one | same |', '| keep | keep |'),
      table('| two | same |', '| keep | keep |', '| new | row |'),
    )).toEqual(['one|two', 'new|row']);
  });

  it('groups the lines of a real source diff', () => {
    const html = lineDiff('a\nold\nb\nc\n', 'a\nnew\nmore\nb\nc\nlast\n')
      .map(line => `<span class="${line.type}">${line.text}\n</span>`).join('');
    expect(changes(html)).toEqual(['-old\n|+new\n|+more\n', '+last\n']);
  });

  it.each([
    ['alone in its paragraph', '', ''],
    ['with text around it', 'Some text before ', ' and after.'],
  ])('finds both images when one is replaced inside a <picture> %s', (_, before, after) => {
    const picture = (src: string) =>
      `${before}<picture><source srcset="dark.png"><img src="${src}"></picture>${after}\n`;
    const root = document.createElement('div');
    root.innerHTML = renderProseDiff(picture('old.png'), picture('new.png'))!.html;
    const images = collectChanges(root).map(run => run.map(el => el.querySelector('img')?.getAttribute('src')));
    expect(images).toEqual([['old.png', 'new.png']]);
  });

  it('separates changes on either side of an unchanged <picture>', () => {
    expect(changes('<ins class="diff-ins">a</ins><picture><source><img></picture><ins class="diff-ins">b</ins>')).toEqual(['a', 'b']);
  });

  it('groups source lines, without counting the words marked inside them', () => {
    expect(changes(
      '<span class="context"> a\n</span>'
      + '<span class="removed">-b <del>c</del>\n</span><span class="added">+b <ins>d</ins>\n</span>'
      + '<span class="separator">...\n</span>'
      + '<span class="added">+e\n</span>',
    )).toEqual(['-b c\n|+b d\n', '+e\n']);
  });
});

describe('stepChange', () => {
  const step = (tops: number[], current: number | null, dir: 1 | -1) =>
    stepChange(tops.length, i => tops[i], current, dir);

  it('returns -1 without changes', () => {
    expect(step([], null, 1)).toBe(-1);
  });

  it('starts at the first change from the top of the document', () => {
    expect(step([100, 900, 2000], null, 1)).toBe(0);
  });

  it('starts from the reading position', () => {
    expect(step([-500, -10, 700], null, 1)).toBe(2);
    expect(step([-500, -10, 700], null, -1)).toBe(1);
  });

  it('steps from the current change', () => {
    expect(step([-500, 100, 700], 1, 1)).toBe(2);
    expect(step([-500, 100, 700], 1, -1)).toBe(0);
  });

  it('wraps at both ends', () => {
    expect(step([0, 1, 2], 2, 1)).toBe(0);
    expect(step([0, 1, 2], 0, -1)).toBe(2);
    expect(step([-3, -2, -1], null, 1)).toBe(0);
    expect(step([1, 2, 3], null, -1)).toBe(2);
  });

  it('measures nothing when stepping from the current change', () => {
    const topOf = vi.fn(() => 0);
    expect(stepChange(3, topOf, 1, 1)).toBe(2);
    expect(topOf).not.toHaveBeenCalled();
  });
});

describe('hasLeftChange', () => {
  const visible = { top: 100, bottom: 800 };
  const above = { top: -300, bottom: -250 };
  const below = { top: 900, bottom: 950 };
  const moved = { settled: true, top: 2000, steppedTo: 500 };

  it('is true once the reader has scrolled the change out of view, either way', () => {
    expect(hasLeftChange(moved, above, visible)).toBe(true);
    expect(hasLeftChange(moved, below, visible)).toBe(true);
  });

  it('is false while any of the change is in view', () => {
    expect(hasLeftChange(moved, { top: 50, bottom: 120 }, visible)).toBe(false);
    expect(hasLeftChange(moved, { top: 790, bottom: 900 }, visible)).toBe(false);
    expect(hasLeftChange(moved, { top: -500, bottom: 2000 }, visible)).toBe(false);
  });

  it('counts a change behind the toolbar as out of view', () => {
    expect(hasLeftChange(moved, { top: 60, bottom: 90 }, visible)).toBe(true);
  });

  it('is false while the step is still scrolling to the change', () => {
    expect(hasLeftChange({ ...moved, settled: false }, below, visible)).toBe(false);
  });

  it('is false where the step stopped, give or take rounding', () => {
    expect(hasLeftChange({ settled: true, top: 501.5, steppedTo: 500 }, below, visible)).toBe(false);
  });
});

describe('closedDetails', () => {
  const closedIds = (html: string) => {
    const root = document.createElement('div');
    root.innerHTML = html;
    return closedDetails(root.querySelector('ins')!).map(d => d.id);
  };

  it('finds each closed level, innermost first', () => {
    expect(closedIds(
      '<details id="a"><summary>A</summary><details id="b" open><summary>B</summary>'
      + '<details id="c"><summary>C</summary><p><ins>x</ins></p></details></details></details>',
    )).toEqual(['c', 'a']);
  });

  it('leaves out one whose summary holds the change', () => {
    expect(closedIds(
      '<details id="a"><summary>A</summary><details id="b"><summary>B <ins>x</ins></summary>text</details></details>',
    )).toEqual(['a']);
  });

  it('is empty when nothing hides the change', () => {
    expect(closedIds('<details open><summary>A</summary><ins>x</ins></details>')).toEqual([]);
  });
});
