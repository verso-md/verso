import { describe, expect, it } from 'vitest';
import { unified } from 'unified';
import remarkParse from 'remark-parse';
import remarkRehype from 'remark-rehype';
import rehypeStringify from 'rehype-stringify';
import { buildSourceElementIndex, buildTextIndex, rangeInText, wrapRange } from './anchor';
import { inDocumentOrder, placesOfComments } from './commentPlaces';
import { addSourcePositions } from './markdown';
import type { AnchorState, Comment } from './types';

const processor = unified().use(remarkParse).use(remarkRehype).use(addSourcePositions).use(rehypeStringify);

function render(text: string): HTMLElement {
  const article = document.createElement('article');
  article.innerHTML = String(processor.processSync(text));
  return article;
}

interface Options { context?: [string, string]; state?: AnchorState }

/** A comment on the part of `text` in `[[…]]`, with the text up to the line ends as context unless given. */
function on(id: string, marked: string, { context, state }: Options = {}): Comment {
  const [before, exact, after] = marked.split(/\[\[|\]\]/);
  const [prefix, suffix] = context ?? [before.split('\n').at(-1)!, after.split('\n')[0]];
  return {
    id, thread_id: id, parent_comment_id: null, contributor: 'c', body: '', created_at: '', last_modified: '', status: 'active',
    anchor: { rev: 'r', start: before.length, end: before.length + exact.length, exact, prefix, suffix },
    anchor_state: state,
  };
}

function find(text: string, comments: Comment[]) {
  const article = render(text);
  const index = buildTextIndex(article);
  const { places, missing } = placesOfComments(article, text, comments, '', buildSourceElementIndex(article), index);
  return { article, index, places, missing: missing.map(c => c.id) };
}

describe('placesOfComments', () => {
  const text = 'We have 20 now.\n\nThe cost is 20 dollars.\n';
  const cost = 'The cost is 20 dollars.';

  it('separates comments with the same offsets and quote that are on different text', () => {
    const attached = on('a', 'We have [[20]] now.\n');
    // Its text was at these offsets before the first paragraph was added.
    const moved = on('b', 'We have [[20]]', { context: ['The cost is ', ' dollars.'], state: 'stale' });
    // Nothing tells where the text of this one is now.
    const gone = on('c', 'We have [[20]]', { context: ['It was ', ' then.'], state: 'orphaned' });
    expect([moved.anchor!.start, moved.anchor!.end]).toEqual([attached.anchor!.start, attached.anchor!.end]);
    for (const comments of [[attached, moved], [moved, attached]]) {
      const { places, index } = find(text, comments);
      const found = Object.fromEntries(places.map(p => [p.comments.map(c => c.id).join(), p.start]));
      expect(found).toEqual({ a: index.fullText.indexOf('20'), b: index.fullText.lastIndexOf('20') });
    }
    // One that can't be found doesn't hide another.
    const apart = 'We had 9 and 20 now.\n\nThe cost is 20 dollars.\n';
    const other = find(apart, [gone, on('a', 'We had 9 and [[20]] now.\n')]);
    expect(other.places.map(p => p.comments.map(c => c.id))).toEqual([['a']]);
    expect(other.missing).toEqual(['c']);
  });

  it('puts comments on the same text together, whatever their context, offsets and state', () => {
    const marked = 'We have 20 now.\n\nThe cost is [[20]] dollars.\n';
    const { places, missing } = find(text, [
      on('new', marked),
      // Re-anchoring stores context without regard to blocks.
      on('refreshed', marked, { context: ['We have 20 now.\n\nThe cost is ', ' dollars.\n'] }),
      on('first', 'We have [[20]] now.\n'),
      on('stale', 'The cost is [[20]] dollars.\n', { state: 'stale' }),
    ]);
    expect(places.map(p => p.comments.map(c => c.id))).toEqual([['new', 'refreshed', 'stale'], ['first']]);
    expect(missing).toEqual([]);
  });

  it('gives offsets that are still right after other places are highlighted', () => {
    const { article, places } = find(text, [
      on('all', `We have 20 now.\n\n[[${cost}]]\n`),
      on('word', 'We have 20 now.\n\nThe cost is [[20]] dollars.\n'),
      on('above', 'We have [[20]] now.\n'),
    ]);
    const marked = places.map(({ start, end }) => {
      const range = rangeInText(buildTextIndex(article), start, end)!;
      const shown = range.toString();
      wrapRange(range, () => document.createElement('mark'));
      return shown;
    });
    expect(marked).toEqual([cost, '20', '20']);
    expect([...article.querySelectorAll('mark')].map(m => m.textContent)).toEqual(['20', cost, '20']);
  });
});

describe('inDocumentOrder', () => {
  const thread = (id: string, start: number | null, state?: AnchorState) => {
    const root = on(id, `${' '.repeat(start ?? 0)}[[x]]`, { state });
    return { root: start === null ? { ...root, anchor: null } : root };
  };
  const order = (threads: ReturnType<typeof thread>[], places: Record<string, number> = {}) =>
    inDocumentOrder(threads, new Map(Object.entries(places))).map(t => t.root.id).join(' ');

  it('goes by where the text is now, not by the offsets of a stale thread', () => {
    // A long section was added on top since `stale` was attached.
    const threads = [thread('stale', 80, 'stale'), thread('top', 100), thread('last', 900), thread('doc', null)];
    expect(order(threads, { stale: 700, top: 95, last: 850 })).toBe('doc top stale last');
  });

  it('goes by the stored offsets as long as no text was looked up', () => {
    expect(order([thread('b', 20), thread('c', 30, 'stale'), thread('doc', null), thread('a', 10)])).toBe('doc a b c');
  });

  it('puts a thread whose text is gone near those that it was next to', () => {
    const threads = [thread('gone2', 60, 'orphaned'), thread('a', 10), thread('gone', 50, 'orphaned'), thread('b', 90), thread('end', 95, 'orphaned')];
    expect(order(threads, { a: 8, b: 70 })).toBe('a gone gone2 b end');
    // The offset of another stale thread says nothing about where that is.
    const stale = [thread('gone', 50, 'orphaned'), thread('moved', 60, 'stale'), thread('b', 90)];
    expect(order(stale, { b: 70, moved: 500 })).toBe('gone b moved');
  });
});
