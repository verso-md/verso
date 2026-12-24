import { describe, expect, it } from 'vitest';
import { unified } from 'unified';
import remarkParse from 'remark-parse';
import remarkGfm from 'remark-gfm';
import remarkRehype from 'remark-rehype';
import rehypeRaw from 'rehype-raw';
import rehypeSanitize from 'rehype-sanitize';
import rehypeStringify from 'rehype-stringify';
import { canonicalize } from './canon';
import { markdownToPlainText } from './anchor';
import { locateInDocument } from './locateInDocument';
import { spanInFile } from './suggestionPreview';
import { addSourcePositions, sanitizeSchema } from './markdown';
import type { AnchorState } from './types';
import { sourceFallbackHtml } from './renderDocument';

// As in DocumentView, minus what doesn't touch source positions.
const processor = unified()
  .use(remarkParse).use(remarkGfm).use(remarkRehype, { allowDangerousHtml: true }).use(rehypeRaw)
  .use(addSourcePositions).use(rehypeSanitize, sanitizeSchema).use(rehypeStringify);

/** An anchor without context for copy `n` (from 0) of `exact` in `text`, as the CLI makes them. */
function anchorFor(text: string, exact: string, n: number) {
  let at = -1;
  for (let i = 0; i <= n; i++) at = text.indexOf(exact, at + 1);
  const start = Array.from(text.slice(0, at)).length;
  return { rev: '', exact, prefix: '', suffix: '', start, end: start + Array.from(exact).length };
}

/** Which copy of `exact` in the page is found, or null. */
function copyFound(
  file: string,
  anchor: ReturnType<typeof anchorFor>,
  html = String(processor.processSync(file)),
  state?: AnchorState,
): number | null {
  const article = document.createElement('article');
  article.innerHTML = html;
  const range = locateInDocument(article, file, anchor, state, '');
  if (!range) return null;
  const before = document.createRange();
  before.setStart(article, 0);
  before.setEnd(range.startContainer, range.startOffset);
  return before.toString().normalize('NFC').split(anchor.exact.normalize('NFC')).length - 1;
}

const crlf = (text: string) => text.replaceAll('\n', '\r\n');
const PLAN = '# Plan\n\n1\n2\n3\n4\n5\n6\n7\n\nSame.\n\n- first\n- Same.\n';

describe('locateInDocument', () => {
  it('finds the copy the anchor is for when the file has other line endings than the committed text', () => {
    for (const file of [PLAN, crlf(PLAN), `\uFEFF${crlf(PLAN)}`, PLAN.replaceAll('\n', ' \n')]) {
      expect(canonicalize(file)).toBe(PLAN);
      for (const n of [0, 1]) {
        expect(copyFound(file, anchorFor(PLAN, 'Same.', n)), JSON.stringify([file, n])).toBe(n);
      }
    }
  });

  it('takes offsets for the file as well', () => {
    const file = crlf(PLAN);
    for (const n of [0, 1]) expect(copyFound(file, anchorFor(file, 'Same.', n))).toBe(n);
  });

  it('tells copies in one paragraph apart', () => {
    // Some offsets also fit another copy in the file; those for the committed text win.
    const text = 'Same.\n'.repeat(12);
    for (let n = 0; n < 12; n++) {
      expect(copyFound(text, anchorFor(text, 'Same.', n))).toBe(n);
      expect(copyFound(crlf(text), anchorFor(text, 'Same.', n))).toBe(n);
    }
  });

  it('counts code points, and finds decomposed text', () => {
    const text = `${'🎉'.repeat(12)}\n\nCaf\u00e9.\n\n- first\n- Caf\u00e9.\n`;
    for (const file of [text, text.normalize('NFD')]) {
      for (const n of [0, 1]) expect(copyFound(file, anchorFor(text, 'Caf\u00e9.', n))).toBe(n);
    }
  });

  it('finds the copy whose context has changed', () => {
    for (const file of [PLAN, crlf(PLAN)]) {
      for (const n of [0, 1]) {
        expect(copyFound(file, { ...anchorFor(PLAN, 'Same.', n), suffix: ' Gone.' })).toBe(n);
        expect(copyFound(file, { ...anchorFor(file, 'Same.', n), suffix: ' Gone.' })).toBe(n);
      }
    }
  });

  it('finds the copy when the anchor has its text as rendered', () => {
    const text = PLAN.replaceAll('Same.', '*Same* one.');
    for (const file of [text, crlf(text)]) {
      for (const n of [0, 1]) {
        expect(copyFound(file, { ...anchorFor(text, '*Same* one.', n), exact: 'Same one.' })).toBe(n);
      }
    }
    // Not the only place where the source has the same text.
    const bold = '**bold** text here\n\nplain\n\nbold text here\n';
    const anchor = { ...anchorFor(bold, '**bold** text', 0), exact: 'bold text' };
    for (const suffix of ['', ' here']) {
      for (const file of [bold, crlf(bold)]) expect(copyFound(file, { ...anchor, suffix })).toBe(0);
    }
  });

  it('finds rendered text in a decomposed file', () => {
    // The second has its offsets within the Markdown, not around it.
    for (const [source, quoted] of [['*Caf\u00e9* one.', '*Caf\u00e9* one.'], ['**Caf\u00e9** one.', 'Caf\u00e9** one.']]) {
      const text = PLAN.replaceAll('Same.', source);
      for (const file of [text, text.normalize('NFD'), crlf(text.normalize('NFD'))]) {
        for (const n of [0, 1]) {
          expect(copyFound(file, { ...anchorFor(text, quoted, n), exact: 'Caf\u00e9 one.' }), JSON.stringify([file, n])).toBe(n);
        }
      }
    }
  });

  it('finds rendered text whose offsets are within Markdown or around HTML', () => {
    for (const [first, start, end] of [
      ['**bold** text here', 2, 13],
      ['**very bold** text here', 7, 18],
      ['<b>bold</b> text here', 0, 16],
    ] as const) {
      const text = `${first}\n\nplain\n\nbold text here\n`;
      for (const suffix of ['', ' here']) {
        const anchor = { rev: '', exact: 'bold text', prefix: '', suffix, start, end };
        for (const file of [text, crlf(text)]) expect(copyFound(file, anchor), file).toBe(0);
      }
    }
  });

  it('finds rendered text whose offsets begin or end within a link', () => {
    for (const [first, start, end] of [
      ['[bold](url) text here', 1, 16],
      ['[bold](url) text here', 0, 16],
      ['bold [text](url) here', 0, 10],
      ['[bold][ref] text here', 1, 16],
    ] as const) {
      const text = `${first}\n\nplain\n\nbold text here\n\n[ref]: url\n`;
      for (const suffix of ['', ' here']) {
        const anchor = { rev: '', exact: 'bold text', prefix: '', suffix, start, end };
        for (const file of [text, crlf(text)]) expect(copyFound(file, anchor), JSON.stringify([file, start, end])).toBe(0);
      }
    }
  });

  it('prefers the copy with the context to text that only renders the same', () => {
    const file = 'The bold *text* xxxx\n\nThe *bold* text here\n';
    const anchor = { rev: '', exact: '*bold* text', prefix: 'The ', suffix: ' here', start: 4, end: 15 };
    for (const f of [file, crlf(file)]) {
      for (const context of [{}, { prefix: '', suffix: '' }]) {
        expect(spanInFile(f, { ...anchor, ...context }, markdownToPlainText).start).toBe(f.indexOf('*bold*'));
      }
    }
    // The same with rendered text in the anchor.
    const plain = 'The *bold* text xxxx\n\nThe bold text here\n';
    expect(copyFound(plain, { ...anchor, exact: 'bold text' })).toBe(1);
  });

  it('prefers the reading of the offsets that keeps more of the context', () => {
    // 6 * 7 is copy 7 in the committed text and copy 6 in the file.
    const text = 'Same.\n'.repeat(12).replace(/^((?:Same\.\n){6}Same\.)\n/, '$1!');
    const file = crlf(text);
    const start = 42;
    const anchor = { rev: '', exact: 'Same.', prefix: 'Gone. ', suffix: '!', start, end: start + 5 };
    expect(file.slice(start, start + 6)).toBe('Same.!');
    expect(copyFound(file, anchor)).toBe(6);
  });

  it('finds rendered text in a document shown as its source', () => {
    const file = '**bold** text here\n\nplain\n\nbold text here\n';
    const anchor = { rev: '', exact: 'bold text', prefix: '', suffix: ' here', start: 0, end: 13 };
    for (const f of [file, crlf(file)]) {
      const article = document.createElement('article');
      article.innerHTML = sourceFallbackHtml(f);
      expect(locateInDocument(article, f, anchor, undefined, '')?.toString()).toBe('**bold** text');
    }
  });

  it('goes by the text around it when the offsets are past the end of the file', () => {
    const anchor = { rev: '', exact: 'Same.', prefix: 'gone ', suffix: ' x', start: 500, end: 505 };
    expect(copyFound('Same. x\n\nmid Same. y\n\nlast Same.', anchor)).toBe(0);
    expect(copyFound('A the b\n\nlast the c the end.', { ...anchor, exact: 'the', prefix: 'was ', suffix: ' gone' })).toBeNull();
  });

  it('follows text past an uncommitted edit above it, not a copy where it was', () => {
    const file = `Same. x\n\n${PLAN.replace('- Same.', '- The Same.')}`;
    const anchor = { ...anchorFor(file, 'Same.', 2), prefix: 'The ', start: 0, end: 5 };
    expect(copyFound(file, anchor)).toBe(2);
    expect(copyFound(crlf(file), anchor)).toBe(2);
  });

  it('finds the copy in a document shown as its source', () => {
    for (const file of [PLAN, crlf(PLAN)]) {
      for (const n of [0, 1]) expect(copyFound(file, anchorFor(PLAN, 'Same.', n), sourceFallbackHtml(file))).toBe(n);
    }
  });

  it('goes by the text around it in a document shown as its source when the offsets are for other text', () => {
    const file = 'Same. x\n\nThe Same. y\n';
    const anchor = { ...anchorFor(file, 'Same.', 1), prefix: 'x The ', suffix: ' y', start: 2, end: 7 };
    expect(copyFound(file, anchor, sourceFallbackHtml(file))).toBe(1);
  });

  describe('with the offsets that an anchor had before it was stale or orphaned', () => {
    const found = (file: string, anchor: ReturnType<typeof anchorFor>, state?: AnchorState) =>
      copyFound(file, anchor, undefined, state);
    const detached = ['stale', 'orphaned'] as const;

    it('does not take text near them for that of the anchor', () => {
      const anchor = { ...anchorFor('The cost is 20 dollars now.\n', '20', 0), prefix: 'The cost is ', suffix: ' dollars now.' };
      const file = 'We shipped 20 boxes this week.\n\nThe price was 20 euros then.\n';
      for (const state of detached) expect(found(file, anchor, state)).toBeNull();
      // One that is attached is only a bit off, by an edit that isn't committed.
      for (const state of ['attached', undefined] as const) expect(found(file, anchor, state)).toBe(0);
    });

    it('finds text that is still at them, not a copy before it', () => {
      const old = 'Limit: 10\n\n---\n\nLimit: 10\n';
      const file = 'Limit: 10\n\n---\n\nLimit: 100\n';
      for (const state of detached) {
        expect(found(file, anchorFor(old, 'Limit: 10', 1), state)).toBe(1);
        expect(found(crlf(file), anchorFor(old, 'Limit: 10', 1), state)).toBe(1);
      }
    });

    it('goes by the text around it when it has moved', () => {
      const anchor = { ...anchorFor('Cost: $10\n', '10', 0), prefix: 'Cost: $' };
      for (const state of detached) expect(found('We have 10 now.\n\nCost: $100\n', anchor, state)).toBe(1);
    });
  });

  it('is null when the text is gone', () => {
    expect(copyFound('Other.\r\n', anchorFor(PLAN, 'Same.', 1))).toBeNull();
  });
});
