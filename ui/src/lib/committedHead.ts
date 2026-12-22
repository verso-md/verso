import { get } from 'svelte/store';
import { getContributors, getDoc, getRevisions } from './api';
import { contributors, contributorsOrder, currentDocId, docEventGeneration, revisions } from './stores';

/**
 * Load the authoritative HEAD after a write, as if it arrived over the WebSocket, so it
 * is applied even if the socket is down and buffered if the user kept typing. Fetched
 * after the write completed, it is never older than the write's own commit; App skips it
 * if something newer is already shown. The revision list is fetched after HEAD so it
 * contains it. Falls back to `result`, the write's own answer, if fetching fails.
 * Returns the HEAD loaded (null if there is none), or false if the reader opened another
 * document meanwhile.
 */
export async function loadCommittedHead(result: { content: string; rev_id: string } | null): Promise<{ content: string; head: string } | null | false> {
  let head = result ? { content: result.content, head: result.rev_id } : null;
  const docId = get(currentDocId);
  // Taken before the fetch: App drops a same-HEAD result if a `doc` event
  // arrived meanwhile (see docEventGeneration).
  const generation = get(docEventGeneration);
  try {
    const fresh = await getDoc(docId);
    const contributorsTicket = contributorsOrder.begin();
    const [r, ct] = await Promise.all([getRevisions(docId), getContributors(docId)]);
    if (get(currentDocId) !== docId) return false;
    revisions.set(r);
    contributorsOrder.apply(contributorsTicket, () => contributors.set(ct));
    if (fresh.head) head = { content: fresh.content, head: fresh.head };
  } catch {
    // Sidebar will refresh on the next WebSocket doc event; use the response.
    if (get(currentDocId) !== docId) return false;
  }
  if (head) {
    window.dispatchEvent(new CustomEvent('verso:committed', {
      detail: { ...head, revisions: get(revisions), generation },
    }));
  }
  return head;
}
