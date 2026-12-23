import { get, writable, type Readable } from 'svelte/store';
import { currentDocId, diffRevisions, doc, imageRevision, selectedRevision, viewMode } from './stores';
import { getRevision } from './api';
import { dropRevisionFromAddress } from './revisionAddress';
import type { Doc, Revision, RevisionWithContent } from './types';

/**
 * Describes the one revision the reader is looking at, or null when the document body
 * follows the latest text. A linked revision can be HEAD: that isn't the same as the
 * latest text, which moves on and can have uncommitted edits.
 */
export interface FixedRevisionView {
  revId: string;
  revision: Revision | null;
}

export function fixedRevisionView(selected: string | null, revisions: Revision[]): FixedRevisionView | null {
  if (selected == null) return null;
  return { revId: selected, revision: revisions.find(r => r.rev_id === selected) ?? null };
}

/**
 * Revision whose content is on screen, i.e. the one a selection's source offsets
 * refer to. While an old revision is shown `doc.head` is already the newer HEAD,
 * so tagging an anchor with it would pair old offsets with the wrong revision.
 */
export function shownRevision(selected: string | null, head: string | null | undefined): string | null {
  return selected ?? head ?? null;
}

let viewSeq = 0;

/**
 * The live document (working copy + HEAD) as last delivered by a load or a
 * live update. While nothing is selected it simply mirrors `doc`; while one
 * revision is on screen applyLatest() keeps it current. "Back to latest"
 * restores it directly, so it includes uncommitted working-copy edits and
 * can't race a push the way a refetch of the HEAD object could.
 */
const live = writable<{ content: string; head: string | null } | null>(null);
export const liveDocument: Readable<{ content: string; head: string | null } | null> = { subscribe: live.subscribe };

doc.subscribe(d => {
  if (d && get(selectedRevision) === null) live.set({ content: d.content, head: d.head });
});

/** The open document's latest text and HEAD, also while one revision is on screen.
 *  Null while no document is loaded. */
export function latestDocument(): { content: string; head: string | null } | null {
  return get(doc) && get(live);
}

/**
 * Apply a newer text of the open document. While one revision is on screen it stays:
 * the new text is only recorded, for the strip and "Back to latest".
 */
export function applyLatest(content: string, head: string | null): void {
  if (get(selectedRevision) !== null) {
    live.set({ content, head });
    doc.update(d => (d ? { ...d, head } : d));
  } else {
    doc.update(d => (d ? { ...d, content, head } : d));
  }
}

let returnsToLatest = 0;

/**
 * What to add to the addresses of the images of the text on screen: `rev=<rev_id>` for a
 * revision's own (see `imageRevision`), or '' for nothing. After a return to the latest text
 * it is a number, so that the address is new: its images may have been replaced meanwhile,
 * and a browser reuses one that the page has loaded before, also if the server says
 * `no-cache`. With `no-store` it doesn't, but then images flash at every live update.
 */
export function imageParameter(): string {
  const rev = get(imageRevision);
  if (rev) return `rev=${rev}`;
  return returnsToLatest ? `reload=${returnsToLatest}` : '';
}

/** Select the revision to show, or null for the latest text. To be called before `doc` gets
 *  the text: its subscribers take that for the latest if nothing is selected, and render it
 *  with `imageParameter()`. */
function select(revision: RevisionWithContent | null): void {
  if (revision === null && get(selectedRevision) !== null) returnsToLatest++;
  imageRevision.set(revision?.assets_by_rev ? revision.rev_id : null);
  selectedRevision.set(revision?.rev_id ?? null);
}

/** The link whose revision is on screen: the document, and `rev` as in the address. */
let shownLink: { docId: string | null; asked: string } | null = null;

/** Whether what is on screen is what `asked`, the address's `rev`, names. */
export function showsLinkedRevision(docId: string | null, asked: string[]): boolean {
  return asked.length === 1 && shownLink?.docId === docId && shownLink.asked === asked[0];
}

/** Show the revision that the address names, of the newly loaded document `d`. */
export function showLinkedRevision(d: Doc, revision: RevisionWithContent, docId: string | null, asked: string): void {
  viewSeq++;
  shownLink = { docId, asked };
  select(revision);
  live.set({ content: d.content, head: d.head });
  doc.set({ ...d, content: revision.content });
}

/** The reader chose something else than the linked revision. */
function leaveLink(): void {
  shownLink = null;
  dropRevisionFromAddress('push');
}

/**
 * Show `revId` in the document body, or the live document when `revId` is
 * null (or is HEAD).
 *
 * Going back to latest is synchronous: it restores the live snapshot. An old
 * revision is fetched first and only then are the selection and content
 * written together, so the strip and the edit guard never disagree with what
 * is on screen — not while the fetch is in flight, and not if it fails (the
 * error propagates and the previous view stays). Only the latest request
 * writes; cancelRevisionRequest() also cancels a pending one. Resolves to
 * whether this request's view was applied (false when it was superseded, or no
 * document is loaded). Once applied, the address no longer names a revision.
 */
export async function viewRevision(revId: string | null): Promise<boolean> {
  const seq = ++viewSeq;
  const current = get(doc);
  if (!current) return false;
  const selection = revId === current.head ? null : revId;
  if (selection === null) {
    const latest = get(live);
    select(null);
    if (latest) doc.set({ ...current, ...latest });
    leaveLink();
    return true;
  }
  const docId = get(currentDocId);
  const rev = await getRevision(selection, docId);
  // Drop the result if a newer request started or the reader moved to another document.
  if (seq !== viewSeq || get(currentDocId) !== docId) return false;
  select(rev);
  doc.update(d => (d ? { ...d, content: rev.content } : d));
  leaveLink();
  return true;
}

/** Cancel any in-flight viewRevision(). */
export function cancelRevisionRequest(): void {
  viewSeq++;
}

/**
 * Drop the revision selection and cancel any in-flight viewRevision().
 * Used on full reloads (navigation, sync merge) and when entering edit mode,
 * so a late response can't put old content under fresh content or the editor.
 */
export function clearRevisionSelection(): void {
  viewSeq++;
  shownLink = null;
  select(null);
}

/**
 * Leave Compare and drop the selected revision pair. Called when the reader opens
 * another document (a link from the prose diff, back/forward), since the pair
 * belongs to the previous document's history.
 */
export function exitCompare(): void {
  viewMode.set('doc');
  diffRevisions.set(null);
}
