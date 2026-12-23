// The Home view's document list, kept up to date by the local daemon.
import { getDocuments, GraphqlError, subscribeDaemonEvents, type DaemonDocument, type DaemonEvent } from './daemonApi';
import { UnreadableReplyError } from './api';
import { coalescedRefetch } from './reviewRefetch';
import { connectionStatus } from './stores';
import type { WorkspaceDoc } from './types';

/** The list after `event`, which carries the document as it is now. */
export function applyEvent(docs: DaemonDocument[], event: DaemonEvent): DaemonDocument[] {
  if (!event.documentId) return docs;
  const others = docs.filter(d => d.id !== event.documentId);
  return event.document ? [...others, event.document] : others;
}

/** The documents to show, in the daemon's order: those still on disk, most
 *  recently used first. */
export function listed(docs: DaemonDocument[]): DaemonDocument[] {
  const compare = (a: string, b: string) => (a < b ? -1 : a > b ? 1 : 0);
  return docs
    .filter(d => d.state !== 'MISSING')
    .sort((a, b) => compare(b.lastUsedAt ?? '', a.lastUsedAt ?? '') || compare(a.id, b.id));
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
 * Call `onChange` with the documents to show, now and whenever they change.
 * Recovers by itself when the connection drops. `onIncompatible`: the daemon
 * is from another version, and no more changes will arrive. `onProblem`: the
 * list can't be fetched just now; it is tried again.
 * Returns a function that stops it.
 */
export function followDocuments(
  onChange: (docs: DaemonDocument[]) => void,
  onIncompatible: () => void,
  onProblem?: () => void,
): () => void {
  let stopped = false;
  let docs: DaemonDocument[] = [];
  // Events that arrive while the list is fetched, which may be older than
  // they are. Replaying one that is older than the list is harmless: whatever
  // changed after it sent an event too.
  let arrived: DaemonEvent[] | null = null;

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
    docs = arrived.reduce(applyEvent, found);
    arrived = null;
    onChange(listed(docs));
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

  const unsubscribe = subscribeDaemonEvents(event => {
    if (event.type === 'SUBSCRIBED' || event.type === 'EVENTS_MISSED') {
      refetch();
    } else if (arrived) {
      arrived.push(event);
    } else {
      docs = applyEvent(docs, event);
      onChange(listed(docs));
    }
  }, giveUp, onProblem);

  function stop() {
    stopped = true;
    unsubscribe();
  }
  return stop;
}

export interface DocSyncStatus {
  kind: 'synced' | 'syncing' | 'offline' | 'remote-ahead' | 'conflict' | 'not-uploaded' | 'paused' | 'unknown-remote' | 'unchecked';
  label: string;
  /** What it means, or what to do about it. */
  detail: string;
}

/** Where a document stands with its remote, or null if it has none. */
export function syncStatusOf(d: DaemonDocument): DocSyncStatus | null {
  if (!d.remoteUrl) return null;
  if (d.syncing) return { kind: 'syncing', label: 'syncing', detail: `Syncing with ${d.remoteUrl}` };
  if (d.excluded) {
    return { kind: 'paused', label: 'sync paused', detail: 'Excluded from syncing. To sync it again, run: verso daemon include' };
  }
  if (d.upload === 'UNKNOWN_REMOTE') {
    return { kind: 'unknown-remote', label: 'not syncing', detail: `This machine hasn't used ${d.remoteUrl} for this document before. To sync with it, run: verso daemon allow` };
  }
  const error = d.syncError ? `Can't sync with ${d.remoteUrl}: ${d.syncError}` : null;
  // `syncState` is from the last sync. A later check may have found that the
  // two sides are the same now.
  if (!d.matchesRemote) {
    const and = error ? `. ${error}` : '';
    if (d.syncState === 'CONFLICT') {
      return { kind: 'conflict', label: 'conflict', detail: `The remote's changes can't be merged automatically. Merge them with: verso merge${and}` };
    }
    if (d.syncState === 'REMOTE_AHEAD') {
      return { kind: 'remote-ahead', label: 'remote updates waiting', detail: `Commit your edits to bring in the remote's changes${and}` };
    }
  }
  if (error) return { kind: 'offline', label: 'offline', detail: error };
  if (d.matchesRemote) return { kind: 'synced', label: 'synced', detail: `What is committed here is the same as on ${d.remoteUrl}` };
  if (d.syncState === 'SYNCED') {
    const detail = d.upload === 'HELD'
      ? 'Changes made here stay on this machine until you run: verso daemon allow'
      : 'Changes made here stay on this machine. To send them, run: verso push';
    return { kind: 'not-uploaded', label: 'not uploaded', detail };
  }
  // The remote may never be contacted.
  if (d.upload === 'KEPT_LOCAL') {
    return { kind: 'not-uploaded', label: 'not uploaded', detail: 'Changes made here stay on this machine, as you chose' };
  }
  return { kind: 'unchecked', label: 'not checked yet', detail: `Not compared with ${d.remoteUrl} yet` };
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
