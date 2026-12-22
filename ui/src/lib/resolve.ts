import { get } from 'svelte/store';
import { DocumentFullError, RateLimitedError, resolveComment } from './api';
import { comments, currentDocId, effectiveIdentity } from './stores';
import type { Comment } from './types';

/**
 * Resolve a thread root, updating the comments store optimistically. On
 * failure the optimistic status is rolled back, unless a WebSocket event has
 * updated the comment in the meantime, and the error is rethrown. If the
 * reader opens another document before the request finishes, the store
 * (now that document's comments) is left alone either way.
 */
export async function resolveThread(root: Comment): Promise<void> {
  const priorLastModified = root.last_modified;
  const docId = get(currentDocId);
  const stale = () => get(currentDocId) !== docId;
  comments.update(all => all.map(c => (c.id === root.id ? { ...c, status: 'resolved' } : c)));
  try {
    const updated = await resolveComment(root.id, get(effectiveIdentity) ?? undefined, docId);
    if (stale()) return;
    comments.update(all => all.map(c => (c.id === updated.id ? updated : c)));
  } catch (e) {
    if (stale()) throw e;
    comments.update(all =>
      all.map(c =>
        c.id === root.id && c.last_modified === priorLastModified ? { ...c, status: 'active' } : c,
      ),
    );
    throw e;
  }
}

/**
 * Error text after resolving `total` threads, of which `reasons` failed. A
 * document-full rejection explains itself and says how to export the
 * document, and a rate-limit rejection says when to try again, so their text
 * is kept even when only some of the threads failed.
 */
export function resolveFailureMessage(reasons: unknown[], total: number): string {
  const summary = reasons.length === total
    ? 'Failed to resolve.'
    : `Failed to resolve ${reasons.length} of ${total}.`;
  const full = reasons.find(
    (r): r is DocumentFullError | RateLimitedError =>
      r instanceof DocumentFullError || r instanceof RateLimitedError,
  );
  if (!full) return summary;
  return reasons.length === total ? full.message : `${summary} ${full.message}`;
}
