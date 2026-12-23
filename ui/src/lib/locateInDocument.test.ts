import { describe, expect, it } from 'vitest';
import { unified } from 'unified';
import remarkParse from 'remark-parse';
import remarkGfm from 'remark-gfm';
import remarkRehype from 'remark-rehype';
import rehypeRaw from 'rehype-raw';
import rehypeSanitize from 'rehype-sanitize';
import rehypeStringify from 'rehype-stringify';
import { canonicalize } from './canon';
import { locateInDocument } from './locateInDocument';
import { addSourcePositions, sanitizeSchema } from './markdown';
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
function copyFound(file: string, anchor: ReturnType<typeof anchorFor>, html = String(processor.processSync(file))): number | null {
  const article = document.createElement('article');
  article.innerHTML = html;
  const range = locateInDocument(article, file, anchor, '');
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
    // With more copies, some offsets fit one copy in the text and another in the file.
    const text = 'Same.\n'.repeat(7);
    for (let n = 0; n < 7; n++) {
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

  it('finds the copy in a document shown as its source', () => {
    for (const file of [PLAN, crlf(PLAN)]) {
      for (const n of [0, 1]) expect(copyFound(file, anchorFor(PLAN, 'Same.', n), sourceFallbackHtml(file))).toBe(n);
    }
  });

  it('goes by the text around it in a document shown as its source when the offsets are for other text', () => {
    const file = 'Same. x\n\nThe Same. y\n';
    const anchor = { ...anchorFor(file, 'Same.', 1), prefix: 'x The ', suffix: ' y', start: 0, end: 6 };
    expect(copyFound(file, anchor, sourceFallbackHtml(file))).toBe(1);
  });

  it('is null when the text is gone', () => {
    expect(copyFound('Other.\r\n', anchorFor(PLAN, 'Same.', 1))).toBeNull();
  });
});
