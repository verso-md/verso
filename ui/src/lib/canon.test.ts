import { describe, expect, it } from 'vitest';
import { canonicalize, canonicalSpan } from './canon';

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

  it('is null for a part of a character that was composed', () => {
    expect(spanOf('Un Cafe\u0301 noir', 'Cafe')).toBeNull();
    expect(spanOf('Un Cafe\u0301 noir', '\u0301 noir')).toBeNull();
  });
});
