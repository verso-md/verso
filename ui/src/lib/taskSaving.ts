// Connects ticked task-list items (taskToggles.ts) to the open document, the server
// and the page's lifecycle.
import { get, writable } from 'svelte/store';
import { getDoc, postDocEdits, type DocEditsResult } from './api';
import { loadCommittedHead } from './committedHead';
import { contributorIdentity, currentDocId, doc, editMode, effectiveIdentityFor, isDirty, pushToast, selectedRevision } from './stores';
import { latestDocument } from './revisionView';
import { createTaskToggles, resultShown } from './taskToggles';

/** The last revision that saved ticks in the open document, until shown or until a
 *  later batch fails. A new object per save. */
export const taskSaved = writable<{ revId: string } | null>(null);

/** Long enough to read and reach Retry. */
const TOAST_MS = 12_000;

/** Show a toast, once someone is there to see it. */
function notify(message: string, retry?: () => void) {
  // A "Saved" from an earlier batch mustn't show beside this.
  taskSaved.set(null);
  const show = () => pushToast(message, TOAST_MS, retry && { label: 'Retry', run: retry });
  if (!document.hidden) { show(); return; }
  document.addEventListener('visibilitychange', show, { once: true });
}

/** Bring the open document up to date after `result`, or after a request whose answer was
 *  lost (null). Resolves to the latest text known, or null as for `applied`. */
async function showLatest(result: DocEditsResult | null) {
  // The live update for the commit usually gets here before the response.
  if (!result || !resultShown(latestDocument(), result)) {
    const committed = result?.rev_id && result.content !== null ? { rev_id: result.rev_id, content: result.content } : null;
    const loaded = await loadCommittedHead(committed);
    if (!loaded) return null;
    // Not on screen: the editor holds unsaved text, or one revision is shown or loading.
    if (get(doc) === null || get(selectedRevision) !== null || (get(editMode) && get(isDirty))) return loaded;
  }
  // App keeps the newest it knows of, which may be newer than what was loaded.
  const d = latestDocument();
  return d?.head ? { content: d.content, head: d.head } : null;
}

export const taskToggles = createTaskToggles({
  send: (docId, baseRev, edits, message, identity) => postDocEdits(baseRev, edits, message, identity, docId),
  // The saved document's author, not the open one's: a batch may be saved after the
  // reader opened another.
  identity: author => effectiveIdentityFor(author && { author }, get(contributorIdentity)),
  applied: showLatest,
  refresh: async docId => {
    if (get(currentDocId) === docId) {
      const latest = await showLatest(null);
      // Null too when the reader opened another document meanwhile.
      if (latest || get(currentDocId) === docId) return latest;
    }
    const { content, head } = await getDoc(docId);
    return head ? { content, head } : null;
  },
  saved: revId => taskSaved.set({ revId }),
  notify,
});

/** Follow the open document and save ticks early when the reader leaves. Returns a cleanup. */
export function connectTaskToggles(): () => void {
  const stops = [
    // Before `doc`: a document's text arrives after its ID.
    currentDocId.subscribe(id => taskToggles.switchDoc(id)),
    doc.subscribe(d => {
      // One revision on screen isn't the latest text.
      if (d?.head && get(selectedRevision) === null) taskToggles.setDoc(d.content, d.head, d.author ?? null);
    }),
    editMode.subscribe(on => { if (on) taskToggles.flush(); }),
    // Entered here or in any other form (a comment, say).
    // After the stores derived from it have caught up.
    contributorIdentity.subscribe(id => { if (id) queueMicrotask(() => taskToggles.identityAnswered()); }),
  ];
  const onBlur = () => taskToggles.flush();
  const onVisibility = () => { if (document.hidden) taskToggles.flush({ urgent: true }); };
  const onPageHide = () => taskToggles.flush({ urgent: true, leaving: true });
  window.addEventListener('blur', onBlur);
  document.addEventListener('visibilitychange', onVisibility);
  window.addEventListener('pagehide', onPageHide);
  return () => {
    stops.forEach(stop => stop());
    window.removeEventListener('blur', onBlur);
    document.removeEventListener('visibilitychange', onVisibility);
    window.removeEventListener('pagehide', onPageHide);
  };
}
