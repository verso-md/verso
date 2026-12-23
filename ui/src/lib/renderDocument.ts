// Guarded Markdown rendering for the document view.
import { nestingTooDeep } from './proseDiff';

export type RenderedDocument =
  | { html: string; fallback: false }
  /** The document couldn't be rendered as prose; `html` shows its source instead. */
  | { html: string; fallback: true };

function escapeHtml(s: string): string {
  return s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
}

/**
 * The document's source as a preformatted block. Its text is the source exactly, so
 * the one source range on it keeps comment anchoring working.
 */
export function sourceFallbackHtml(md: string): string {
  return `<pre class="source-fallback" data-source-start="0" data-source-end="${md.length}"><code>${escapeHtml(md)}</code></pre>`;
}

/**
 * V8 and WebKit throw RangeError("Maximum call stack size exceeded"); Firefox throws
 * InternalError("too much recursion"). Other RangeErrors (an invalid string length, a
 * bad array size) are real bugs and are rethrown.
 */
function isStackOverflow(e: unknown): boolean {
  if (!(e instanceof Error)) return false;
  if (e.name === 'InternalError') return true;
  return e instanceof RangeError && /call stack|too much recursion/i.test(e.message);
}

/**
 * Render `md` with `render`, or show its source when it can't be rendered. The
 * unified pipeline recurses once per nesting level, so lists, blockquotes or raw HTML
 * nested a few thousand levels deep overflow the stack (sooner on smaller browser
 * stacks). Documents past MAX_NESTING (checked on the source, before parsing) skip
 * rendering; any other stack overflow is caught the same way.
 */
export function renderDocument(md: string, render: (md: string) => string): RenderedDocument {
  if (nestingTooDeep(md)) return { html: sourceFallbackHtml(md), fallback: true };
  try {
    return { html: render(md), fallback: false };
  } catch (e) {
    if (!isStackOverflow(e)) throw e;
    console.warn('[verso] Document too deeply nested to render; showing its source.', e);
    return { html: sourceFallbackHtml(md), fallback: true };
  }
}

/**
 * The DOM range of an anchor in the source fallback, from its UTF-16 offsets into
 * `source`. The fallback's text is the source, except that parsing HTML makes every
 * line ending a \n. Returns null when there is no fallback or the offsets don't hold
 * `exact` (the document changed under the anchor); callers then match on prefix and suffix.
 */
export function findInSourceFallback(
  root: Element,
  source: string,
  exact: string,
  start: number,
  end: number,
): Range | null {
  const pre = root.querySelector('pre.source-fallback');
  if (!pre || !exact || start < 0 || end < start) return null;
  if (source.slice(start, end) !== exact) return null;
  const shown = (at: number) => source.slice(0, at).replace(/\r\n/g, '\n').length;
  const [shownStart, shownEnd] = [shown(start), shown(end)];

  const range = document.createRange();
  const walker = document.createTreeWalker(pre, NodeFilter.SHOW_TEXT);
  let offset = 0;
  let startSet = false;
  for (let node = walker.nextNode() as Text | null; node; node = walker.nextNode() as Text | null) {
    const nodeEnd = offset + node.length;
    if (!startSet && nodeEnd > shownStart) {
      range.setStart(node, shownStart - offset);
      startSet = true;
    }
    if (startSet && nodeEnd >= shownEnd) {
      range.setEnd(node, shownEnd - offset);
      return range;
    }
    offset = nodeEnd;
  }
  return null;
}
