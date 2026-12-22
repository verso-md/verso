import { describe, expect, it } from 'vitest';
import { unified } from 'unified';
import remarkParse from 'remark-parse';
import remarkGfm from 'remark-gfm';
import remarkRehype from 'remark-rehype';
import rehypeRaw from 'rehype-raw';
import rehypeSanitize from 'rehype-sanitize';
import rehypeStringify from 'rehype-stringify';
import { findInSourceFallback, renderDocument, sourceFallbackHtml } from './renderDocument';
import { sanitizeSchema } from './markdown';

// The document view's pipeline, minus its component-local plugins.
const processor = unified()
  .use(remarkParse)
  .use(remarkGfm)
  .use(remarkRehype, { allowDangerousHtml: true })
  .use(rehypeRaw)
  .use(rehypeSanitize, sanitizeSchema)
  .use(rehypeStringify);
const render = (md: string) => String(processor.processSync(md));

describe('renderDocument', () => {
  it('renders ordinary documents unchanged', () => {
    const md = '# Title\n\n> quoted\n> > nested\n\n- a\n  - b\n\n<div>raw</div>\n';
    expect(renderDocument(md, render)).toEqual({ html: render(md), fallback: false });
  });

  it('shows the source of a blockquote 3,000 levels deep instead of throwing', () => {
    const md = 'Intro & <b>\n\n' + '>'.repeat(3000) + ' deep\n';
    const out = renderDocument(md, render);
    expect(out.fallback).toBe(true);
    expect(out.html).toBe(sourceFallbackHtml(md));
    const pre = new DOMParser().parseFromString(out.html, 'text/html').querySelector('pre')!;
    expect(pre.textContent).toBe(md);
    expect(pre.dataset.sourceStart).toBe('0');
    expect(pre.dataset.sourceEnd).toBe(String(md.length));
    expect(pre.querySelector('b')).toBeNull();
  });

  it('falls back when the real pipeline overflows on raw HTML nesting', () => {
    // Raw HTML nesting isn't counted by the source check. This relies on rehype-raw
    // really overflowing on 5,000 nested <div>s; if it ever stops recursing per level,
    // this fails for a good reason (the synthetic test below still covers the catch).
    const md = '<div>'.repeat(5000) + 'x' + '</div>'.repeat(5000) + '\n';
    expect(renderDocument(md, render).fallback).toBe(true);
  });

  it('falls back on a stack overflow RangeError', () => {
    const overflow = new RangeError('Maximum call stack size exceeded');
    expect(renderDocument('x', () => { throw overflow; }).fallback).toBe(true);
  });

  it('rethrows other RangeErrors', () => {
    expect(() => renderDocument('x', () => { throw new RangeError('Invalid string length'); })).toThrow('Invalid string length');
  });

  it("falls back on Firefox's InternalError", () => {
    const tooMuchRecursion = Object.assign(new Error('too much recursion'), { name: 'InternalError' });
    expect(renderDocument('x', () => { throw tooMuchRecursion; }).fallback).toBe(true);
  });

  it('rethrows errors other than stack overflow', () => {
    expect(() => renderDocument('x', () => { throw new TypeError('boom'); })).toThrow('boom');
  });
});

describe('findInSourceFallback', () => {
  function mount(md: string): HTMLElement {
    const root = document.createElement('article');
    root.innerHTML = sourceFallbackHtml(md);
    return root;
  }
  const usv = (s: string) => Array.from(s).length;

  it('finds the occurrence the offsets point at, not the first match', () => {
    // Whitespace runs shift a normalized match position away from the raw offset.
    const md = 'a' + ' '.repeat(200) + 'word word\n';
    const start = md.indexOf('word');
    const range = findInSourceFallback(mount(md), md, 'word', start, start + 4)!;
    expect(range.toString()).toBe('word');
    expect(range.startOffset).toBe(start);
  });

  it('converts USV offsets to UTF-16 past astral characters', () => {
    const md = '😀😀 x x\n';
    const second = md.lastIndexOf('x');
    const start = usv(md.slice(0, second));
    const range = findInSourceFallback(mount(md), md, 'x', start, start + 1)!;
    expect(range.startOffset).toBe(second);
  });

  it('maps across text nodes split by existing highlights', () => {
    const md = 'one two three\n';
    const root = mount(md);
    const code = root.querySelector('code')!;
    code.innerHTML = 'one <mark>two</mark> three\n';
    const range = findInSourceFallback(root, md, 'two three', 4, 13)!;
    expect(range.toString()).toBe('two three');
  });

  it('returns null when the offsets no longer hold the text, or there is no fallback', () => {
    const md = 'one two\n';
    expect(findInSourceFallback(mount(md), md, 'two', 0, 3)).toBeNull();
    expect(findInSourceFallback(mount(md), md, 'two', 4, 99)).toBeNull();
    expect(findInSourceFallback(document.createElement('article'), md, 'two', 4, 7)).toBeNull();
  });
});
