import { describe, expect, it } from 'vitest';
import { canonicalize, canonicalSpan, fileSpan } from './canon';

describe('canonicalize', () => {
  it('gives what the server does', () => {
    for (const [text, canonical] of [
      ['', '\n'],
      ['\n\n', '\n'],
      ['\uFEFF\uFEFFa', 'a\n'],
      ['a\r\nb\rc\n', 'a\nb\nc\n'],
      ['a   \nb\t\nc  \t\nd\t  \n', 'a  \nb\nc\nd  \n'],
      ['a\u00a0\nb\uFEFF\n', 'a\nb\uFEFF\n'],
      ['a\n   \nb\n', 'a\n  \nb\n'],
      ['a\n\n\n\n\nb\n\n\nc', 'a\n\n\nb\n\n\nc\n'],
      ['Cafe\u0301\n', 'Caf\u00e9\n'],
    ]) {
      expect(canonicalize(text)).toBe(canonical);
      expect(canonicalize(canonical)).toBe(canonical);
    }
  });
});

describe('canonicalSpan', () => {
  const spanOf = (content: string, text: string) => {
    const start = content.lastIndexOf(text);
    const canonical = canonicalize(content);
    const at = canonicalSpan(content, canonical, { start, end: start + text.length });
    return at && [at.start, canonical.slice(at.start, at.end)];
  };

  it('follows text past what changed before it, and in it', () => {
    expect(spanOf('\uFEFFa\r\n\r\n\r\n\r\n\r\nb c\r\nd\r\n', 'c\r\nd')).toEqual([6, 'c\nd']);
    expect(spanOf('Un Cafe\u0301 noir', 'Cafe\u0301')).toEqual([3, 'Caf\u00e9']);
  });

  it('gives what canonicalizing the text before each end does', () => {
    const parts = ['a', ' ', '  ', '\t', '\n', '\r\n', '\r', '\uFEFF', 'e\u0301', '\u0301', '🎉'];
    let seed = 1;
    const random = (n: number) => (seed = (seed * 48271) % 2147483647) % n;
    for (let i = 0; i < 3000; i++) {
      const content = Array.from({ length: 1 + random(12) }, () => parts[random(parts.length)]).join('');
      const canonical = canonicalize(content);
      const start = random(content.length);
      const end = start + 1 + random(content.length - start);
      const upTo = (at: number) => canonicalize(`${content.slice(0, at)}x`).slice(0, -2);
      const [before, through] = [upTo(start), upTo(end)];
      const fits = canonical.startsWith(before) && canonical.startsWith(through) && before.length < through.length;
      expect(canonicalSpan(content, canonical, { start, end }), JSON.stringify([content, start, end]))
        .toEqual(content === canonical ? { start, end } : fits ? { start: before.length, end: through.length } : null);
    }
  });

  it('goes over a document once for many spans', () => {
    // Canonicalizing up to each one takes about 5 seconds, the time limit of a test.
    const content = 'Some words on a line.\r\n'.repeat(20_000);
    const canonical = canonicalize(content);
    for (let i = 19_000; i < 20_000; i++) {
      expect(canonicalSpan(content, canonical, { start: i * 23, end: i * 23 + 4 })).toEqual({ start: i * 22, end: i * 22 + 4 });
    }
  });

  it('is null for a part of a character that was composed', () => {
    expect(spanOf('Un Cafe\u0301 noir', 'Cafe')).toBeNull();
    expect(spanOf('Un Cafe\u0301 noir', '\u0301 noir')).toBeNull();
  });
});

describe('fileSpan', () => {
  it('undoes canonicalSpan', () => {
    const parts = ['a', ' ', '  ', '\t', '\n', '\r\n', '\r', '\uFEFF', 'e\u0301', '\u0301', '🎉'];
    let seed = 1;
    const random = (n: number) => (seed = (seed * 48271) % 2147483647) % n;
    let mapped = 0;
    for (let i = 0; i < 3000; i++) {
      const content = Array.from({ length: 1 + random(12) }, () => parts[random(parts.length)]).join('');
      const canonical = canonicalize(content);
      const start = random(content.length);
      const span = canonicalSpan(content, canonical, { start, end: start + 1 + random(content.length - start) });
      if (!span) continue;
      mapped++;
      const back = fileSpan(content, canonical, span);
      expect(canonicalSpan(content, canonical, back), JSON.stringify([content, span, back])).toEqual(span);
    }
    expect(mapped).toBeGreaterThan(1000);
  });

  it('takes a character whole when its marks are reordered', () => {
    const at = (content: string, start: number, end: number) => {
      const span = fileSpan(content, canonicalize(content), { start, end });
      return content.slice(span.start, span.end);
    };
    expect(at('L\u0304\u0323X\n', 0, 1)).toBe('L\u0304\u0323');
    expect(at('L\u0304\u0323X\n', 1, 2)).toBe('X');
    // Composes to two characters, and no part of it to the first or the second.
    expect(at('a\u0301\u0323X\n', 0, 1)).toBe('a\u0301\u0323');
    expect(at('a\u0301\u0323X\n', 1, 3)).toBe('a\u0301\u0323X');
    expect(at('a\u0301\u0323X\n', 2, 3)).toBe('X');
    expect(at('\u1112\u1161\u11ab\u1100\u1161\n', 1, 2)).toBe('\u1100\u1161');
  });

  it('gives source that composes to the span, with reordered marks', () => {
    const parts = ['a', 'L', 'q', ' ', '\r\n', '\u0301', '\u0304', '\u0323', '\u1112', '\u1161', '\u11ab', '\u09c7', '\u09be', '🎉'];
    let seed = 7;
    const random = (n: number) => (seed = (seed * 48271) % 2147483647) % n;
    for (let i = 0; i < 3000; i++) {
      const content = `x${Array.from({ length: 1 + random(10) }, () => parts[random(parts.length)]).join('')}`;
      const canonical = canonicalize(content);
      const start = random(canonical.length);
      const end = start + 1 + random(canonical.length - start);
      const span = fileSpan(content, canonical, { start, end });
      expect(canonicalize(`x${content.slice(span.start, span.end)}`), JSON.stringify([content, start, end]))
        .toContain(canonical.slice(start, end).trim().replace(/^[\p{M}\u1160-\u11ff]+/u, ''));
    }
  });

  it('keeps a combining mark with its letter', () => {
    expect(fileSpan('Un Cafe\u0301 noir', 'Un Caf\u00e9 noir\n', { start: 3, end: 7 })).toEqual({ start: 3, end: 8 });
    expect(fileSpan('Un Cafe\u0301 noir', 'Un Caf\u00e9 noir\n', { start: 7, end: 12 })).toEqual({ start: 8, end: 13 });
  });
});
