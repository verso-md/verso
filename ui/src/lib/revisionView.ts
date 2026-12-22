import { get } from 'svelte/store';
import { currentDocId, diffRevisions, doc, selectedRevision, viewMode } from './stores';
import { getRevision } from './api';
import type { Revision } from './types';

/**
 * Describes the older revision the reader is looking at, or null when the
 * document body shows HEAD. Selecting HEAD itself in the sidebar counts as
 * viewing HEAD.
 */
export interface OldRevisionView {
  revId: string;
  revision: Revision | null;
}

export function oldRevisionView(
  selected: string | null,
  head: string | null | undefined,
  revisions: Revision[],
): OldRevisionView | null {
  if (selected == null || selected === head) return null;
  return { revId: selected, revision: revisions.find(r => r.rev_id === selected) ?? null };
}

/**
 * Revision whose content is on screen, i.e. the one a selection's source offsets
 * refer to. While an old revision is shown `doc.head` is already the newer HEAD,
 * so tagging an anchor with it would pair old offsets with the wrong revision.
 */
export function shownRevision(
  selected: string | null,
  head: string | null | undefined,
  revisions: Revision[],
): string | null {
  return oldRevisionView(selected, head, revisions)?.revId ?? head ?? null;
}

let viewSeq = 0;

/**
 * The live document (working copy + HEAD) as last delivered by a load or a
 * live update. While nothing is selected it simply mirrors `doc`; while an
 * old revision is on screen the WS handler keeps it current through
 * recordLiveDoc(). "Back to latest" restores it directly, so it includes
 * uncommitted working-copy edits and can't race a push the way a refetch of
 * the HEAD object could.
 */
let liveDoc: { content: string; head: string | null } | null = null;

doc.subscribe(d => {
  if (d && get(selectedRevision) === null) liveDoc = { content: d.content, head: d.head };
});

/**
 * The latest document text, even while an old revision is on screen (where
 * `doc.content` holds that revision's text). Null before the first load.
 */
export function liveDocContent(): string | null {
  return liveDoc?.content ?? null;
}

/** Record a live update that arrived while an old revision is being shown. */
export function recordLiveDoc(content: string, head: string | null): void {
  liveDoc = { content, head };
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
 * writes; clearRevisionSelection() also cancels a pending one. Resolves to
 * whether this request's view was applied (false when it was superseded).
 */
export async function viewRevision(revId: string | null): Promise<boolean> {
  const seq = ++viewSeq;
  const current = get(doc);
  const selection = revId === (current?.head ?? null) ? null : revId;
  if (selection === null) {
    selectedRevision.set(null);
    const live = liveDoc;
    if (live) doc.update(d => (d ? { ...d, content: live.content, head: live.head } : d));
    return true;
  }
  const docId = get(currentDocId);
  const rev = await getRevision(selection, docId);
  // Drop the result if a newer request started or the reader moved to another document.
  if (seq !== viewSeq || get(currentDocId) !== docId) return false;
  selectedRevision.set(selection);
  doc.update(d => (d ? { ...d, content: rev.content } : d));
  return true;
}

/**
 * Drop the old-revision selection and cancel any in-flight viewRevision().
 * Used on full reloads (navigation, sync merge) and when entering edit mode,
 * so a late response can't put old content under fresh content or the editor.
 */
export function clearRevisionSelection(): void {
  viewSeq++;
  selectedRevision.set(null);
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
