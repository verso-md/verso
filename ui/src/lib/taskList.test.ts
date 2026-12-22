import { describe, expect, it } from 'vitest';
import { changeMessage, markerMap, sameExceptTicks, taskMarkers, taskText, withChanges } from './taskList';

/** `md` with the marker at each found offset ticked. */
const tickAll = (md: string) => withChanges(md, taskMarkers(md).map(offset => ({ offset, checked: true })));

describe('taskMarkers', () => {
  it.each([
    ['bullets', '- [ ] a\n* [ ] b\n+ [ ] c\n', '- [x] a\n* [x] b\n+ [x] c\n'],
    ['ordered', '1. [ ] a\n2. [ ] b\n\n10) [ ] c\n', '1. [x] a\n2. [x] b\n\n10) [x] c\n'],
    ['nested', '- [ ] a\n  - [ ] b\n    1. [ ] c\n', '- [x] a\n  - [x] b\n    1. [x] c\n'],
    ['a nested item on its parent\'s line', '- - [ ] a\n', '- - [x] a\n'],
    ['loose', '- [ ] a\n\n- [ ] b\n\n  more\n', '- [x] a\n\n- [x] b\n\n  more\n'],
    ['quoted', '> - [ ] a\n>   - [ ] b\n', '> - [x] a\n>   - [x] b\n'],
    ['uppercase', '- [X] a\n', '- [x] a\n'],
    ['multi-byte text', '# 🧳 旅\n\n- [ ] 👨‍👩‍👧 靴下\n- [ ] é\n', '# 🧳 旅\n\n- [x] 👨‍👩‍👧 靴下\n- [x] é\n'],
    ['indented and widely spaced', '  -   [ ] a\n', '  -   [x] a\n'],
  ])('finds %s', (_name, md, ticked) => {
    expect(tickAll(md)).toBe(ticked);
  });

  it.each([
    ['plain items and text', '- a [ ] b\n\n[ ] c\n'],
    ['code', '```\n- [ ] a\n```\n\n    - [ ] b\n'],
    ['frontmatter', '---\nx:\n- [ ] a\n---\n\ntext\n'],
    ['no space after', '- [ ]a\n'],
  ])('ignores %s', (_name, md) => {
    expect(taskMarkers(md)).toEqual([]);
  });
});

describe('sameExceptTicks', () => {
  const md = '- [ ] a\n- [x] b\n';
  it('sees only ticks change', () => {
    expect(sameExceptTicks(md, '- [X] a\n- [ ] b\n', taskMarkers(md))).toBe(true);
    expect(sameExceptTicks(md, '- [x] a\n- [x] c\n', taskMarkers(md))).toBe(false);
    expect(sameExceptTicks(md, '- [-] a\n- [x] b\n', taskMarkers(md))).toBe(false);
    expect(sameExceptTicks(md, md + '\n', taskMarkers(md))).toBe(false);
  });
});

describe('markerMap', () => {
  const from = '- [ ] a\n- [ ] socks\n- [ ] b\n- [ ] socks\n';
  const [a, socks1, b, socks2] = taskMarkers(from);

  it('follows items past edits elsewhere, and past ticks', () => {
    const to = '# 🧳\n\n- [x] a\n- [x] socks\n- [ ] new\n- [ ] b\n- [ ] socks\n';
    const [a2, s1, , b2, s2] = taskMarkers(to);
    const move = markerMap(from, to);
    expect([a, socks1, b, socks2].map(move)).toEqual([a2, s1, b2, s2]);
  });

  it('gives up on an item that changed or went', () => {
    const move = markerMap(from, '- [ ] a!\n- [ ] socks\n- [ ] socks\n');
    expect(move(a)).toBeNull();
    expect(move(b)).toBeNull();
    expect(move(socks2)).not.toBeNull();
  });

  it('lines up with the text a save gives back for a file stored differently', () => {
    const raw = '\uFEFF# Trip \r\n\r\n- [ ] cafe\u0301 \r\n- [ ] socks\r\n';
    const saved = '# Trip\n\n- [x] caf\u00e9\n- [ ] socks\n';
    const move = markerMap(raw, saved);
    expect(taskMarkers(raw).map(move)).toEqual(taskMarkers(saved));
  });

  it('gives up on identical items when one of them is deleted', () => {
    const move = markerMap(from, '- [ ] a\n- [ ] b\n- [ ] socks\n');
    expect([socks1, socks2].map(move)).toEqual([null, null]);
    expect(move(a)).toBe(a);
  });

  it('gives up on identical items when another is added', () => {
    const md = '- [ ] a\n- [ ] medicine\n  daily\n';
    const move = markerMap(md, '- [ ] medicine\n  daily\n- [ ] a\n- [ ] medicine\n  daily\n');
    expect(move(taskMarkers(md)[1])).toBeNull();
  });

  it('reads a bare CR as a line break', () => {
    const raw = '- [ ] a\r- [ ] b\r';
    const saved = '- [x] a\n- [ ] b\n';
    expect(taskMarkers(raw).map(markerMap(raw, saved))).toEqual(taskMarkers(saved));
    expect(taskText(raw, taskMarkers(raw)[0])).toBe('a');
  });
});

describe('changeMessage', () => {
  const message = (md: string, states: boolean[]) =>
    changeMessage(md, taskMarkers(md).map((offset, i) => ({ offset, checked: states[i] })));

  it('names a single item by its plain text', () => {
    expect(message('- [ ] passport\n', [true])).toBe('Check "passport"');
    expect(message('1. [x] **The** [pass](x.md) `port`\n   more\n', [false])).toBe('Uncheck "The pass port"');
  });

  it('truncates long text between characters', () => {
    expect(message(`- [ ] ${'🧦'.repeat(50)}\n`, [true])).toBe(`Check "${'🧦'.repeat(40)}…"`);
  });

  it('counts several', () => {
    const md = '- [ ] a\n- [ ] b\n- [ ] c\n';
    expect(message(md, [true, true, true])).toBe('Check 3 items');
    expect(message(md, [false, false, false])).toBe('Uncheck 3 items');
    expect(message(md, [true, true, false])).toBe('Check 2 items, uncheck 1');
    expect(message('- [ ] a\n- [ ] b\n', [true, false])).toBe('Check 1 item, uncheck 1');
  });

  it('has something to say about an item with no text', () => {
    const md = '- [ ] ![](a.png)\n';
    expect(taskText(md, taskMarkers(md)[0])).toBe('');
    expect(message(md, [true])).toBe('Check 1 item');
  });
});
