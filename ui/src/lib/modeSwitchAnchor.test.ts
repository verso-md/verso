import { describe, expect, it } from 'vitest';
import { ModeSwitchTrips, sameViewState, type ModeSwitchAnchor, type ViewState, clampOffset, elementForOffset, lineStartAt, mapOffset, offsetTop, pickTopBlock, skipLinePrefix, type SourceBox } from './modeSwitchAnchor';

const box = (start: number, end: number, top: number, bottom: number): SourceBox => ({ start, end, top, bottom });

describe('pickTopBlock', () => {
  it('picks a long paragraph straddling the top edge', () => {
    const blocks = [box(0, 10, -400, -350), box(12, 900, -300, 200), box(902, 950, 210, 260)];
    expect(pickTopBlock(blocks, 0)).toEqual(blocks[1]);
  });

  it('picks the first block below the edge when the edge falls in a gap', () => {
    const blocks = [box(0, 10, -100, -20), box(12, 40, 30, 80), box(42, 60, 90, 120)];
    expect(pickTopBlock(blocks, 0)).toEqual(blocks[1]);
  });

  it('picks the deepest item of a nested list straddling the edge', () => {
    // ul > li > (p, ul > li)
    const outerUl = box(0, 100, -200, 300);
    const outerLi = box(0, 100, -200, 300);
    const innerUl = box(20, 100, -50, 300);
    const innerLi = box(22, 60, -50, 40);
    const p = box(2, 18, -200, -60);
    expect(pickTopBlock([outerUl, outerLi, p, innerUl, innerLi], 0)).toEqual(innerLi);
  });

  it('prefers the narrower of two blocks starting at the same offset', () => {
    const ul = box(0, 100, -10, 200);
    const li = box(0, 30, -10, 40);
    expect(pickTopBlock([ul, li], 0)).toBe(li);
    expect(pickTopBlock([li, ul], 0)).toBe(li);
  });

  it('picks the first block when scrolled to the top', () => {
    const blocks = [box(0, 10, 48, 90), box(12, 40, 100, 140)];
    expect(pickTopBlock(blocks, 0)).toEqual(blocks[0]);
  });

  it('is null for an empty document or when every block is above the edge', () => {
    expect(pickTopBlock([], 0)).toBeNull();
    expect(pickTopBlock([box(0, 10, -100, -50)], 0)).toBeNull();
  });
});

describe('lineStartAt', () => {
  const text = '---\ntitle: x\n---\n\n# Head\n\nPara one\nwraps here.\n';

  it('is the start of the line holding the offset', () => {
    const offset = text.indexOf('wraps') + 3;
    expect(lineStartAt(text, offset)).toBe(text.indexOf('wraps'));
  });

  it('keeps an offset already at a line start', () => {
    expect(lineStartAt(text, text.indexOf('# Head'))).toBe(text.indexOf('# Head'));
  });

  it('counts frontmatter lines like any others', () => {
    expect(lineStartAt(text, text.indexOf('x'))).toBe(text.indexOf('title'));
  });

  it('clamps an offset past the end', () => {
    expect(lineStartAt(text, 10_000)).toBe(text.length);
    expect(lineStartAt('abc\ndef', 10_000)).toBe(4);
  });

  it('is 0 for an empty document or a negative offset', () => {
    expect(lineStartAt('', 5)).toBe(0);
    expect(lineStartAt('abc', -3)).toBe(0);
  });
});

describe('clampOffset', () => {
  it('keeps offsets within the text', () => {
    expect(clampOffset('abc', 2)).toBe(2);
    expect(clampOffset('abc', 9)).toBe(3);
    expect(clampOffset('abc', -1)).toBe(0);
    expect(clampOffset('abc', Number.NaN)).toBe(0);
  });
});

describe('elementForOffset', () => {
  it('picks the deepest element holding the offset', () => {
    const p = { start: 10, end: 80 };
    const strong = { start: 20, end: 30 };
    expect(elementForOffset([p, strong], 25)).toBe(strong);
    expect(elementForOffset([p, strong], 40)).toBe(p);
  });

  it('picks the deepest item of a nested list', () => {
    const ul = { start: 0, end: 60 };
    const li = { start: 0, end: 60 };
    const innerUl = { start: 20, end: 60 };
    const innerLi = { start: 22, end: 40 };
    expect(elementForOffset([ul, li, innerUl, innerLi], 30)).toBe(innerLi);
  });

  it('keeps a cursor at the end of a block in that block', () => {
    const a = { start: 0, end: 10 };
    const b = { start: 12, end: 30 };
    expect(elementForOffset([a, b], 10)).toBe(a);
  });

  it('prefers the later of two touching elements at their shared offset', () => {
    const strong = { start: 0, end: 10 };
    const em = { start: 10, end: 20 };
    expect(elementForOffset([strong, em], 10)).toBe(em);
  });

  it('picks the next block when the offset is between blocks', () => {
    const a = { start: 0, end: 10 };
    const b = { start: 12, end: 30 };
    const bInline = { start: 14, end: 20 };
    expect(elementForOffset([a, b, bInline], 11)).toBe(b);
  });

  it('picks the last element for an offset past the end', () => {
    const a = { start: 0, end: 10 };
    const b = { start: 12, end: 30 };
    expect(elementForOffset([a, b], 500)).toBe(b);
  });

  it('is null with nothing rendered', () => {
    expect(elementForOffset([], 0)).toBeNull();
  });
});

describe('skipLinePrefix', () => {
  it('moves past indentation and quote markers', () => {
    expect(skipLinePrefix('  - item', 0)).toBe(2);
    expect(skipLinePrefix('> > para', 0)).toBe(4);
    expect(skipLinePrefix('\tcode', 0)).toBe(1);
  });

  it('stops at a line break and at the end', () => {
    expect(skipLinePrefix('a  \n  b', 1)).toBe(3);
    expect(skipLinePrefix('   ', 0)).toBe(3);
    expect(skipLinePrefix('', 4)).toBe(0);
  });
});

describe('Read → Edit → Read round trip', () => {
  // A nested item and a quoted paragraph both start after their line's prefix.
  const text = '- outer\n  - inner\n\n> quoted\n';
  const outerUl = { start: 0, end: 17 };
  const outerLi = { start: 0, end: 17 };
  const innerUl = { start: 10, end: 17 };
  const innerLi = { start: 10, end: 17 };
  const quote = { start: 19, end: 27 };
  const quoted = { start: 21, end: 27 };
  const elements = [outerUl, outerLi, innerUl, innerLi, quote, quoted];

  it('comes back to the nested item, not its parent', () => {
    const cursor = lineStartAt(text, innerLi.start);
    expect(cursor).toBe(8);
    expect(elementForOffset(elements, skipLinePrefix(text, cursor))).toBe(innerLi);
  });

  it('comes back to the quoted paragraph, not the quote', () => {
    const cursor = lineStartAt(text, quoted.start);
    expect(elementForOffset(elements, skipLinePrefix(text, cursor))).toBe(quoted);
  });
});

describe('mapOffset', () => {
  it('keeps offsets before an edit', () => {
    expect(mapOffset('abc def ghi', 'abc XYZ def ghi', 2)).toBe(2);
  });

  it('shifts offsets after an edit', () => {
    const from = 'one\ntwo\nthree';
    const to = 'one\ninserted line\ntwo\nthree';
    expect(mapOffset(from, to, from.indexOf('three'))).toBe(to.indexOf('three'));
    expect(mapOffset(to, from, to.indexOf('three'))).toBe(from.indexOf('three'));
  });

  it('clamps offsets inside an edit into the replacement', () => {
    expect(mapOffset('abcdefgh', 'abXh', 5)).toBe(3);
    expect(mapOffset('abXh', 'abcdefgh', 2)).toBe(2);
  });

  it('handles identical, empty, and out-of-range input', () => {
    expect(mapOffset('same', 'same', 99)).toBe(4);
    expect(mapOffset('', 'new text', 0)).toBe(0);
    expect(mapOffset('old text', '', 5)).toBe(0);
    expect(mapOffset('abc', 'abcd', -2)).toBe(0);
  });

  it('keeps an unchanged passage between two edits in place, both ways', () => {
    const from = 'first line\n\nkeep this passage\n\nlast line';
    const to = 'first line, edited at length\n\nkeep this passage\n\nlast line, also edited';
    const at = from.indexOf('this');
    expect(mapOffset(from, to, at)).toBe(to.indexOf('this'));
    expect(mapOffset(to, from, to.indexOf('this'))).toBe(at);
  });

  it('keeps the column on a line edited before the offset', () => {
    const from = 'intro\nalpha beta gamma\noutro';
    const to = 'intro\nalpha NEW beta gamma\noutro';
    expect(mapOffset(from, to, from.indexOf('gamma'))).toBe(to.indexOf('gamma'));
  });

  it('maps an offset on a deleted line to where the hunk is', () => {
    const from = 'a\nremoved\nb';
    const to = 'a\nb';
    expect(mapOffset(from, to, from.indexOf('moved'))).toBe(2);
  });

  it('keeps text between two edits on one line in place, both ways', () => {
    const from = 'before target after';
    const to = 'LONG before target after!';
    expect(mapOffset(from, to, from.indexOf('target'))).toBe(to.indexOf('target'));
    expect(mapOffset(to, from, to.indexOf('target'))).toBe(from.indexOf('target'));
  });

  it('keeps a word between two edits in a wrapped paragraph, past an edited line', () => {
    const from = 'intro\nOne two three keep four five.\noutro';
    const to = 'intro, longer\nOne 2 three keep four 5.\noutro';
    expect(mapOffset(from, to, from.indexOf('keep') + 2)).toBe(to.indexOf('keep') + 2);
    expect(mapOffset(to, from, to.indexOf('keep') + 2)).toBe(from.indexOf('keep') + 2);
  });

  it('treats CRLF and LF lines as unchanged, both ways', () => {
    const crlf = 'one\r\ntwo words\r\nthree\r\n';
    const lf = 'one\ntwo words\nthree\n';
    expect(mapOffset(crlf, lf, crlf.indexOf('words'))).toBe(lf.indexOf('words'));
    expect(mapOffset(lf, crlf, lf.indexOf('words'))).toBe(crlf.indexOf('words'));
    expect(mapOffset(crlf, lf, crlf.indexOf('three'))).toBe(lf.indexOf('three'));
    expect(mapOffset(lf, crlf, lf.indexOf('three'))).toBe(crlf.indexOf('three'));
    // At a line's end: the end of the same line on the other side.
    expect(mapOffset(crlf, lf, crlf.indexOf('\r'))).toBe(lf.indexOf('\n'));
    expect(mapOffset(lf, crlf, lf.indexOf('\n'))).toBe(crlf.indexOf('\r'));
    expect(mapOffset(crlf, lf, crlf.length)).toBe(lf.length);
  });

  it('keeps a line start across adjacent edited CRLF list lines, both ways', () => {
    const lf = '- NEW outer\n  - NEW child\n';
    const crlf = '- old outer\r\n  - old child\r\n';
    // The child's line start: after the line break, not on it.
    expect(mapOffset(lf, crlf, lf.indexOf('  - NEW child'))).toBe(crlf.indexOf('  - old child'));
    expect(mapOffset(crlf, lf, crlf.indexOf('  - old child'))).toBe(lf.indexOf('  - NEW child'));
    // And the line end maps to the line end.
    expect(mapOffset(lf, crlf, lf.indexOf('\n'))).toBe(crlf.indexOf('\r'));
    expect(mapOffset(crlf, lf, crlf.indexOf('\n'))).toBe(lf.indexOf('\n'));
  });

  it('keeps CRLF lines in place around a real edit', () => {
    const crlf = 'one\r\ntwo\r\nthree';
    const lf = 'one\nTWO, edited\nthree';
    expect(mapOffset(crlf, lf, crlf.indexOf('three'))).toBe(lf.indexOf('three'));
    expect(mapOffset(lf, crlf, lf.indexOf('three'))).toBe(crlf.indexOf('three'));
  });

  it('handles repeated text at the edit boundary', () => {
    // Prefix and suffix would overlap in "aaa" → "aaaa"; offsets stay in range.
    expect(mapOffset('aaa', 'aaaa', 3)).toBe(3);
    expect(mapOffset('aaaa', 'aaa', 4)).toBe(3);
  });
});

describe('offsetTop', () => {
  it('places an offset as far down the box as it is through the range', () => {
    expect(offsetTop(box(100, 200, 0, 400), 100)).toBe(0);
    expect(offsetTop(box(100, 200, 0, 400), 150)).toBe(200);
    expect(offsetTop(box(100, 200, 0, 400), 200)).toBe(400);
  });

  it('maps the end of the range to the top of the last line', () => {
    expect(offsetTop(box(0, 30, 100, 126), 30, 26)).toBe(100);
    expect(offsetTop(box(0, 300, 100, 360), 300, 20)).toBe(340);
  });

  it('clamps offsets outside the range and copes with an empty one', () => {
    expect(offsetTop(box(100, 200, 10, 50), 40)).toBe(10);
    expect(offsetTop(box(100, 200, 10, 50), 900)).toBe(50);
    expect(offsetTop(box(5, 5, 10, 50), 5)).toBe(10);
  });
});

describe('ModeSwitchTrips', () => {
  const text = 'para one\n\npara two\n';
  const read: ViewState = { view: 'read', source: text, scrollTop: 36006 };
  const edit: ViewState = { view: 'edit', source: text, topLine: 10, scrollTop: 4.5 };
  const readPlace: ModeSwitchAnchor = { target: 'edit', source: text, offset: 10, blockEnd: 18, top: -109.25 };
  // What capturing afresh gives on trip n: a couple of pixels further off each time.
  const editPlace = (n: number): ModeSwitchAnchor => ({ target: 'read', source: text, offset: 10, head: 10, top: -111 - 2 * n });
  const freshRead = (n: number): ModeSwitchAnchor => ({ ...readPlace, top: readPlace.top - 2 * n });

  it('goes back to the first place captured in each view over many untouched round trips', () => {
    const trips = new ModeSwitchTrips();
    expect(trips.leave(read, readPlace)).toBe(readPlace);
    trips.arrive(edit);
    for (let n = 0; n < 12; n++) {
      expect(trips.leave(edit, editPlace(n))).toEqual({ ...readPlace, target: 'read', returning: true });
      trips.arrive(read);
      // The first editor place every time, so nothing re-derived adds up.
      expect(trips.leave(read, freshRead(n))).toEqual({ ...editPlace(0), target: 'edit', returning: true });
      trips.arrive(edit);
    }
  });

  it('captures afresh once the reader has touched the view', () => {
    const trips = new ModeSwitchTrips();
    trips.leave(read, readPlace);
    trips.arrive(edit);
    trips.touch();
    expect(trips.leave(edit, editPlace(5))).toEqual(editPlace(5));
    trips.arrive(read);
    // Untouched since: back to the editor place just captured, not an older one.
    expect(trips.leave(read, freshRead(1))).toEqual({ ...editPlace(5), target: 'edit', returning: true });
    trips.arrive(edit);
    // Not the reading place from before the touch, which is stale: the one
    // captured when the reading view, opened from the editor's place, was left.
    expect(trips.leave(edit, editPlace(6))).toEqual({ ...freshRead(1), target: 'read', returning: true });
    trips.arrive(read);
    // From here on, round trips settle on the new places.
    expect(trips.leave(read, freshRead(2))).toEqual({ ...editPlace(5), target: 'edit', returning: true });
    trips.arrive(edit);
    expect(trips.leave(edit, editPlace(7))).toEqual({ ...freshRead(1), target: 'read', returning: true });
  });

  it('settles on the new passage after a trip interrupted by moving', () => {
    // Read at A → Edit, move to B → Read → Edit → Read: back at B, not A.
    const trips = new ModeSwitchTrips();
    const placeA = readPlace;
    trips.leave(read, placeA);
    trips.arrive(edit);
    trips.touch();
    const placeB = editPlace(9);
    trips.leave(edit, placeB);
    trips.arrive(read);
    const readAtB = freshRead(4);
    expect(trips.leave(read, readAtB)).toEqual({ ...placeB, target: 'edit', returning: true });
    trips.arrive(edit);
    const toRead = trips.leave(edit, editPlace(10));
    expect(toRead).not.toEqual({ ...placeA, target: 'read', returning: true });
    expect(toRead).toEqual({ ...readAtB, target: 'read', returning: true });
  });

  it('captures afresh after an edit, even without input it saw', () => {
    const trips = new ModeSwitchTrips();
    trips.leave(read, readPlace);
    trips.arrive(edit);
    expect(trips.leave({ ...edit, source: text + 'x' }, editPlace(2))).toEqual(editPlace(2));
  });

  it('captures afresh after a scroll that came without input', () => {
    const trips = new ModeSwitchTrips();
    trips.leave(read, readPlace);
    trips.arrive(edit);
    expect(trips.leave({ ...edit, topLine: 40 }, editPlace(3))).toEqual(editPlace(3));
    trips.arrive(read);
    expect(trips.leave({ ...read, scrollTop: 36400 }, freshRead(3))).toEqual(freshRead(3));
  });

  it('captures afresh when a view opened without a place', () => {
    const trips = new ModeSwitchTrips();
    trips.leave(read, readPlace);
    // The editor opened at the top (no place), so nothing arrived.
    expect(trips.leave(edit, editPlace(0))).toEqual(editPlace(0));
  });
});

describe('sameViewState', () => {
  const s: ViewState = { view: 'read', source: 'a', scrollTop: 100 };
  it('allows scroll rounding and nothing else', () => {
    expect(sameViewState(s, { ...s, scrollTop: 101.5 })).toBe(true);
    expect(sameViewState(s, { ...s, scrollTop: 103 })).toBe(false);
    expect(sameViewState(s, { ...s, source: 'b' })).toBe(false);
    expect(sameViewState(s, { ...s, view: 'edit' })).toBe(false);
    expect(sameViewState({ ...s, topLine: 4 }, { ...s, topLine: 5 })).toBe(false);
  });
});
