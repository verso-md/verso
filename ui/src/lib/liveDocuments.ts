// The Home view's document list, kept up to date by the local daemon.
import { getDocuments, getOpenItems, GraphqlError, subscribeDaemonEvents, type DaemonDocument, type DaemonEvent, type OpenItem } from './daemonApi';
import { docBase, UnreadableReplyError } from './api';
import { coalescedRefetch } from './reviewRefetch';
import { connectionStatus } from './stores';
import type { WorkspaceDoc } from './types';

/** Update `docs`, by ID, from `event`, which carries the document as it is now. */
export function applyEvent(docs: Map<string, DaemonDocument>, event: DaemonEvent): void {
  if (!event.documentId) return;
  if (event.document) docs.set(event.documentId, event.document);
  else docs.delete(event.documentId);
}

/** The documents in the daemon's order: most recently used first. */
export function listed(docs: Iterable<DaemonDocument>): DaemonDocument[] {
  const compare = (a: string, b: string) => (a < b ? -1 : a > b ? 1 : 0);
  return [...docs]
    .sort((a, b) => compare(b.lastUsedAt ?? '', a.lastUsedAt ?? '') || compare(a.id, b.id));
}

/** The lists on Home. Each document is in one of them. */
export type DocList = 'documents' | 'archived' | 'missing';

export function listOf(d: DaemonDocument): DocList {
  if (d.archived) return 'archived';
  return d.state === 'MISSING' ? 'missing' : 'documents';
}

/** The page of the document an item is in, opened at that item. */
export function openItemHref(item: OpenItem): string {
  const kind = item.__typename === 'CommentActivity' ? 'comment' : 'suggestion';
  return `${docBase(item.documentId)}#${kind}=${encodeURIComponent(item.id)}`;
}

/** The document as `/api/workspace` lists it. */
export function asWorkspaceDoc(d: DaemonDocument): WorkspaceDoc {
  const path = d.path.replace(/\\/g, '/').replace(/^\/+/, '');
  return {
    local_id: d.id,
    path: path.replace(/\.md$/, ''),
    title: d.title,
    filename: path.slice(path.lastIndexOf('/') + 1),
    default: false,
  };
}

/**
 * Call `onChange` with all documents, now and whenever they change, at
 * most once per frame: the daemon sends an event per document as it reads them.
 * Recovers by itself when the connection drops. `onIncompatible`: the daemon
 * is from another version, and no more changes will arrive. `onProblem`: the
 * list can't be fetched just now; it is tried again. `onOpenItems`: the
 * unresolved comments and pending suggestions in them, now and when they may
 * have changed. `onOpenItemsProblem`: those can't be fetched just now; they are
 * tried again.
 * Returns a function that stops it.
 */
export function followDocuments(
  onChange: (docs: DaemonDocument[]) => void,
  onIncompatible: () => void,
  onProblem?: () => void,
  onOpenItems?: (items: OpenItem[]) => void,
  onOpenItemsProblem?: () => void,
): () => void {
  let stopped = false;
  let docs = new Map<string, DaemonDocument>();
  let frame: number | null = null;
  // Events that arrive while the list is fetched, which may be older than
  // they are. Replaying one that is older than the list is harmless: whatever
  // changed after it sent an event too.
  let arrived: DaemonEvent[] | null = null;

  function show() {
    if (frame !== null) cancelAnimationFrame(frame);
    frame = null;
    onChange(listed(docs.values()));
  }

  function giveUp() {
    if (stopped) return;
    stop();
    // Nothing is retried any more, so don't show "offline, still retrying".
    connectionStatus.set('connecting');
    onIncompatible();
  }

  const refetch = coalescedRefetch(async () => {
    if (stopped) return true;
    arrived = [];
    let found: DaemonDocument[];
    try {
      found = await getDocuments();
    } catch (e) {
      if (!(e instanceof GraphqlError || e instanceof UnreadableReplyError)) throw e;
      giveUp();
      return true;
    }
    if (stopped) return true;
    docs = new Map(found.map(d => [d.id, d]));
    for (const event of arrived) applyEvent(docs, event);
    arrived = null;
    show();
    return true;
  }, {
    // Until it works: events alone don't make up for a list that is missing.
    maxErrorRetries: Infinity,
    retryDelayMs: 2000,
    onError: e => {
      if (stopped) return;
      console.error('Failed to fetch the documents:', e);
      onProblem?.();
    },
  });

  // Fetched rather than put together from events, which don't tell when an
  // item was resolved, changed or deleted.
  const refetchItems = coalescedRefetch(async () => {
    if (stopped) return true;
    try {
      const items = await getOpenItems();
      if (!stopped) onOpenItems?.(items);
    } catch (e) {
      if (!(e instanceof GraphqlError || e instanceof UnreadableReplyError)) throw e;
      giveUp();
    }
    return true;
  }, {
    maxErrorRetries: Infinity,
    retryDelayMs: 2000,
    onError: e => {
      if (stopped) return;
      console.error('Failed to fetch the open comments:', e);
      onOpenItemsProblem?.();
    },
  });
  let itemsTimer: ReturnType<typeof setTimeout> | null = null;
  /** Fetch the items soon, once for a burst of events. */
  function itemsChanged() {
    if (!onOpenItems) return;
    itemsTimer ??= setTimeout(() => {
      itemsTimer = null;
      refetchItems();
    }, ITEMS_DELAY_MS);
  }

  const unsubscribe = subscribeDaemonEvents(event => {
    itemsChanged();
    if (event.type === 'SUBSCRIBED' || event.type === 'EVENTS_MISSED') {
      refetch();
    } else if (arrived) {
      arrived.push(event);
    } else {
      applyEvent(docs, event);
      frame ??= requestAnimationFrame(show);
    }
  }, giveUp, onProblem);

  function stop() {
    stopped = true;
    if (frame !== null) cancelAnimationFrame(frame);
    if (itemsTimer !== null) clearTimeout(itemsTimer);
    unsubscribe();
  }
  return stop;
}

/** Not shorter: at startup the daemon sends events for as long as it takes to
 *  read every document, and has to look at all of them for each answer. */
const ITEMS_DELAY_MS = 500;

export interface DocSyncStatus {
  kind: 'synced' | 'syncing' | 'offline' | 'remote-ahead' | 'conflict' | 'not-uploaded' | 'paused' | 'unknown-remote' | 'deleted' | 'unchecked';
  label: string;
  /** What it means, or what to do about it. */
  detail: string;
}

/** Where a document stands with its remote, or null if it has none, or isn't
 *  synced because it is archived or missing. */
export function syncStatusOf(d: DaemonDocument): DocSyncStatus | null {
  if (!d.remoteUrl || listOf(d) !== 'documents') return null;
  const command = (name: string) => `verso ${name} ${d.shellPath}`;
  if (d.upload === 'DELETED') {
    return { kind: 'deleted', label: 'deleted from server', detail: `The document was deleted from ${d.remoteUrl}. This copy and its history stay here` };
  }
  if (d.syncing) return { kind: 'syncing', label: 'syncing', detail: `Syncing with ${d.remoteUrl}` };
  if (d.excluded) {
    return { kind: 'paused', label: 'sync paused', detail: `Excluded from syncing. To sync it again, run: ${command('daemon include')}` };
  }
  if (d.upload === 'UNKNOWN_REMOTE') {
    return { kind: 'unknown-remote', label: 'not syncing', detail: `This machine hasn't used ${d.remoteUrl} for this document before. To sync with it, run: ${command('daemon allow')}` };
  }
  // Whatever the last sync or check found, for whoever wonders about uploads.
  const consent = d.upload === 'KEPT_LOCAL'
    ? `Changes made here stay on this machine, as you chose. To allow uploads, run: ${command('daemon allow')}`
    : d.upload === 'HELD'
      ? `Uploads not allowed yet. Changes made here stay on this machine until you run: ${command('daemon allow')}`
      : null;
  const withConsent = (detail: string) => (consent ? `${detail}. ${consent}` : detail);
  const error = d.syncError ? `Can't sync with ${d.remoteUrl}: ${d.syncError}` : null;
  // `syncState` is from the last sync. A later check may have found that the
  // two sides are the same now.
  if (!d.matchesRemote) {
    // The message names the command that merges, with the file and revision.
    const because = (summary: string) => (d.syncMessage ? `${summary}: ${d.syncMessage}` : summary) + (error ? `. ${error}` : '');
    if (d.syncState === 'CONFLICT') {
      return { kind: 'conflict', label: 'conflict', detail: withConsent(because("The remote's changes can't be merged automatically")) };
    }
    if (d.syncState === 'REMOTE_AHEAD') {
      return { kind: 'remote-ahead', label: 'remote updates waiting', detail: withConsent(because("The remote's changes aren't brought in yet")) };
    }
  }
  if (error) return { kind: 'offline', label: 'offline', detail: withConsent(error) };
  if (d.matchesRemote) return { kind: 'synced', label: 'synced', detail: withConsent(`What is committed here is the same as on ${d.remoteUrl}`) };
  // Also without a sync: the remote may never be contacted.
  if (d.upload === 'KEPT_LOCAL' && consent) return { kind: 'not-uploaded', label: 'not uploading', detail: consent };
  // Where uploads are allowed, a sync or a check is still to come.
  if (d.syncState === 'SYNCED' && d.upload !== 'ALLOWED') {
    const detail = consent ?? `Changes made here stay on this machine. To send them, run: ${command('push')}`;
    return { kind: 'not-uploaded', label: 'not uploading', detail };
  }
  return { kind: 'unchecked', label: 'not checked yet', detail: `The document as it is now hasn't been compared with ${d.remoteUrl} yet` };
}

/** The unresolved comments and pending suggestions, leaving out zeros and
 *  counts that aren't known yet. */
export function reviewCounts(d: DaemonDocument): string[] {
  const count = (n: number | null, noun: string) => (n ? [`${n} ${noun}${n === 1 ? '' : 's'}`] : []);
  return [...count(d.unresolvedCommentCount, 'comment'), ...count(d.pendingSuggestionCount, 'suggestion')];
}

/** How long before `now` the time `iso` was, in words. */
export function timeAgo(iso: string, now: number): string {
  const at = new Date(iso);
  const minutes = Math.floor((now - at.getTime()) / 60_000);
  if (isNaN(minutes)) return '';
  if (minutes < 1) return 'just now';
  if (minutes < 60) return `${minutes} min ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours} h ago`;
  const days = Math.floor(hours / 24);
  if (days === 1) return 'yesterday';
  if (days < 7) return `${days} days ago`;
  return at.toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: 'numeric' });
}
