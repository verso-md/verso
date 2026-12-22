import { describe, expect, it } from 'vitest';
import { closeDrawerAfterPick, formatAge, formatRevisionTime, fullTimestamp, nextComparePicks } from './revisionList';

describe('formatRevisionTime', () => {
  it('always shows the date, year and time, however recent', () => {
    const now = new Date();
    const recent = new Date(now.getTime() - 5 * 60 * 1000);
    const label = formatRevisionTime(recent.toISOString());
    expect(label).not.toMatch(/ago|just now/);
    expect(label).toContain(String(recent.getFullYear()));
    expect(formatRevisionTime(new Date(2026, 7, 21, 14, 24, 5).toISOString())).toBe('Aug 21, 2026, 14:24');
  });

  it('zero-pads hours and minutes', () => {
    expect(formatRevisionTime(new Date(2026, 0, 3, 9, 5).toISOString())).toBe('Jan 3, 2026, 09:05');
  });

  it('tells apart revisions from the same day', () => {
    const a = new Date(2026, 7, 21, 9, 0).toISOString();
    const b = new Date(2026, 7, 21, 17, 30).toISOString();
    expect(formatRevisionTime(a)).not.toBe(formatRevisionTime(b));
  });

  it('returns unparseable input unchanged', () => {
    expect(formatRevisionTime('not a date')).toBe('not a date');
  });
});

describe('formatAge', () => {
  const now = new Date(2026, 10, 18, 12, 0, 0);
  const ago = (seconds: number) => new Date(now.getTime() - seconds * 1000).toISOString();

  it('is relative within a day, then the date with its year', () => {
    expect(formatAge(ago(10), now)).toBe('just now');
    expect(formatAge(ago(5 * 60), now)).toBe('5m ago');
    expect(formatAge(ago(3 * 3600), now)).toBe('3h ago');
    expect(formatAge(new Date(2026, 7, 21, 14, 0).toISOString(), now)).toBe('Aug 21, 2026');
  });

  it('is empty for unparseable input', () => {
    expect(formatAge('not a date', now)).toBe('');
  });
});

describe('fullTimestamp', () => {
  it('returns local ISO with an offset that round-trips to the same instant', () => {
    const input = '2026-08-21T14:24:05Z';
    const out = fullTimestamp(input);
    expect(out).toMatch(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}[+-]\d{2}:\d{2}$/);
    expect(Date.parse(out)).toBe(Date.parse(input));
  });

  it('uses the local date and time', () => {
    const d = new Date(2026, 7, 21, 9, 5, 7);
    expect(fullTimestamp(d.toISOString()).slice(0, 19)).toBe('2026-08-21T09:05:07');
  });

  it('returns unparseable input unchanged', () => {
    expect(fullTimestamp('bogus')).toBe('bogus');
  });
});

describe('nextComparePicks', () => {
  it('adds the first and second picks', () => {
    expect(nextComparePicks([], 'a')).toEqual(['a']);
    expect(nextComparePicks(['a'], 'b')).toEqual(['a', 'b']);
  });

  it('removes a pick when clicked again', () => {
    expect(nextComparePicks(['a', 'b'], 'a')).toEqual(['b']);
    expect(nextComparePicks(['a'], 'a')).toEqual([]);
  });

  it('starts a new comparison when a full pair is followed by another click', () => {
    expect(nextComparePicks(['a', 'b'], 'c')).toEqual(['c']);
  });
});

describe('closeDrawerAfterPick', () => {
  function setup() {
    const toggle = document.createElement('button');
    const strip = document.createElement('button');
    document.body.append(toggle, strip);
    toggle.focus();
    let closed = 0;
    return { toggle, strip, close: () => { closed++; }, closed: () => closed };
  }

  it('leaves the drawer open on a wide screen', () => {
    const t = setup();
    expect(closeDrawerAfterPick({ narrow: false, stripButton: t.strip, close: t.close })).toBe(false);
    expect(t.closed()).toBe(0);
    expect(document.activeElement).toBe(t.toggle);
  });

  it('on a phone, moves focus to the strip and closes the drawer', () => {
    const t = setup();
    const focusAtClose: Element[] = [];
    closeDrawerAfterPick({ narrow: true, stripButton: t.strip, close: () => { focusAtClose.push(document.activeElement!); t.close(); } });
    expect(t.closed()).toBe(1);
    // Focus is on the strip before the panel closes, so the panel doesn't pull it back.
    expect(focusAtClose).toEqual([t.strip]);
  });

  it('back on HEAD (no strip), just closes', () => {
    const t = setup();
    expect(closeDrawerAfterPick({ narrow: true, stripButton: null, close: t.close })).toBe(true);
    expect(t.closed()).toBe(1);
  });
});
