import type { SourceElementBounds, TextIndex } from './anchor';
import { offsetsInText } from './anchor';
import { locateInDocument } from './locateInDocument';
import type { Comment } from './types';

/** Comments on the same text, which share one highlight. */
export interface CommentPlace {
  /** Where the text is in `TextIndex.fullText`. */
  start: number;
  end: number;
  comments: Comment[];
}

/**
 * Where the text of each of `comments` is in `article`, the rendered `content`, in the
 * order of the first comment on each. Every one is found by its own anchor: those with
 * the same offsets and quote can be on different text, as the offsets of a stale one are
 * from before that, and those on the same text can have different context.
 */
export function placesOfComments(
  article: Element,
  content: string,
  comments: Comment[],
  definitions: string,
  sourceIndex: SourceElementBounds[],
  index: TextIndex,
): { places: CommentPlace[]; missing: Comment[] } {
  const places = new Map<string, CommentPlace>();
  const missing: Comment[] = [];
  for (const comment of comments) {
    if (!comment.anchor?.exact) continue;
    const range = locateInDocument(article, content, comment.anchor, comment.anchor_state, definitions, sourceIndex, index);
    const at = range && offsetsInText(index, range);
    if (!at) {
      missing.push(comment);
      continue;
    }
    const key = `${at.start}-${at.end}`;
    const place = places.get(key);
    if (place) place.comments.push(comment);
    else places.set(key, { ...at, comments: [comment] });
  }
  return { places: [...places.values()], missing };
}

/**
 * `threads` in the order of the text they are on, with those on the whole document first.
 * `places` has where that text begins, by comment ID. The offsets of a thread that isn't
 * attached are for an older text, so they only count if its text wasn't found: then it
 * comes before the first thread that is attached further down than that.
 */
export function inDocumentOrder<T extends { root: Comment }>(threads: T[], places: ReadonlyMap<string, number>): T[] {
  const storedStart = (thread: T) => thread.root.anchor!.start;
  const anchored = threads.filter(t => t.root.anchor);
  const placed = anchored.filter(t => places.has(t.root.id));
  placed.sort((a, b) => places.get(a.root.id)! - places.get(b.root.id)! || storedStart(a) - storedStart(b));
  const isKnown = (t: T) => places.has(t.root.id) && (t.root.anchor_state ?? 'attached') === 'attached';

  const ordered = [...placed];
  const others = anchored.filter(t => !places.has(t.root.id)).sort((a, b) => storedStart(a) - storedStart(b));
  for (const thread of others) {
    const next = ordered.findIndex(t => isKnown(t) && storedStart(t) > storedStart(thread));
    ordered.splice(next < 0 ? ordered.length : next, 0, thread);
  }
  return [...threads.filter(t => !t.root.anchor), ...ordered];
}
