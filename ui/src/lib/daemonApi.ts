// What only the local daemon has in its GraphQL API (`/graphql`). `verso serve`
// has just the document API there; `getCapabilities` tells.
import { apiFetch, HttpError, readJson, UnreadableReplyError } from './api';
import { keepSocketOpen } from './liveSocket';

export interface ServerCapabilities {
  /** It lists the documents on this machine. */
  localDocuments: boolean;
  /** It syncs documents with their remotes by itself. */
  backgroundSync: boolean;
  /** Documents can be pinned, archived, relocated and forgotten. */
  documentControls: boolean;
}

/** A document on this machine, as the daemon knows it. */
export interface DaemonDocument {
  /** The `<id>` in the document's page, `/d/<id>`. */
  id: string;
  path: string;
  /** `path`, starting with `~/` in the user's home directory. */
  displayPath: string;
  /** `path` as one word of a command, quoted where the shell needs it. */
  shellPath: string;
  title: string;
  state: 'ACTIVE' | 'COLD' | 'EXCLUDED' | 'ARCHIVED' | 'MISSING';
  excluded: boolean;
  /** With the button here. */
  pinned: boolean;
  /** In `[daemon] pinned` of the user's config, which only an edit there changes. */
  pinnedByConfig: boolean;
  archived: boolean;
  /** Null without a remote. */
  upload: 'ALLOWED' | 'HELD' | 'UNKNOWN_REMOTE' | 'KEPT_LOCAL' | 'OFF' | 'DELETED' | null;
  lastUsedAt: string | null;
  remoteUrl: string | null;
  /** Null until the daemon has read the document. */
  unresolvedCommentCount: number | null;
  pendingSuggestionCount: number | null;
  lastActivityAt: string | null;
  /** How the last sync left the document. Null if there was none. */
  syncState: 'SYNCED' | 'REMOTE_AHEAD' | 'CONFLICT' | null;
  /** Why `syncState` is `REMOTE_AHEAD` or `CONFLICT`, and what to do. */
  syncMessage: string | null;
  /** Whether the remote had what is committed here when last checked. */
  matchesRemote: boolean;
  syncing: boolean;
  /** Why the last try to check or sync with the remote failed, if it did. */
  syncError: string | null;
}

/** An unresolved comment or a pending suggestion. */
export interface OpenItem {
  __typename: 'CommentActivity' | 'SuggestionActivity';
  id: string;
  documentId: string;
  documentTitle: string;
  /** Who wrote it, such as "Ann", or "claude for Ann" for an agent. */
  author: string;
  createdAt: string;
  /** The start of the comment, or of the suggested text. */
  snippet: string;
  /** For a comment. */
  isReply?: boolean;
}

export interface DaemonEvent {
  type: 'SUBSCRIBED' | 'DOCUMENT_ADDED' | 'DOCUMENT_UPDATED' | 'DOCUMENT_REMOVED' | 'EVENTS_MISSED';
  documentId: string | null;
  document: DaemonDocument | null;
}

const DOCUMENT_FIELDS = `id path displayPath shellPath title state excluded pinned pinnedByConfig archived upload lastUsedAt remoteUrl
  unresolvedCommentCount pendingSuggestionCount lastActivityAt
  syncState syncMessage matchesRemote syncing syncError`;

/** The server doesn't know something this page asked for: it is from another
 *  version. Asking again won't help. */
export class GraphqlError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'GraphqlError';
  }
}

/** The daemon understood a request, but couldn't do it. The message is its own. */
export class RefusedError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'RefusedError';
  }
}

async function query<T>(text: string, variables?: Record<string, unknown>): Promise<T> {
  const res = await apiFetch('/graphql', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ query: text, variables }),
  });
  if (!res.ok) throw new HttpError(res.status, `POST /graphql failed: ${res.status}`);
  const { data, errors } = await readJson<{ data?: T | null; errors?: { message: string; path?: unknown[] }[] }>(res);
  // An error with a path is from answering the query, such as an index that
  // can't be read just now. One without is about the query itself.
  if (errors?.[0]?.path?.length) throw new RefusedError(errors[0].message);
  if (errors?.length || !data) throw new GraphqlError(errors?.[0]?.message ?? 'no data');
  return data;
}

/** What this server offers, or null if it has no daemon API. */
export async function getCapabilities(): Promise<ServerCapabilities | null> {
  try {
    const { capabilities } = await query<{ capabilities: ServerCapabilities }>(
      '{ capabilities { localDocuments backgroundSync documentControls } }',
    );
    return capabilities;
  } catch (e) {
    // `verso serve` answers with an error, as it doesn't know these fields. A
    // server without `/graphql` can answer 404, 405 or a page.
    const hasNone = e instanceof HttpError && (e.status === 404 || e.status === 405);
    if (hasNone || e instanceof UnreadableReplyError || e instanceof GraphqlError) return null;
    throw e;
  }
}

/** Every document the daemon knows, including archived ones and those no
 *  longer on disk. */
export async function getDocuments(): Promise<DaemonDocument[]> {
  const { documents } = await query<{ documents: DaemonDocument[] }>(
    `{ documents(includeExcluded: true, includeArchived: true) { ${DOCUMENT_FIELDS} } }`,
  );
  return documents;
}

/** The most items `getOpenItems` returns. */
export const MAX_OPEN_ITEMS = 50;

/** The latest unresolved comments and pending suggestions in all documents
 *  that aren't archived, newest first. */
export async function getOpenItems(): Promise<OpenItem[]> {
  const fields = 'id documentId documentTitle author createdAt snippet';
  const { recentActivity } = await query<{ recentActivity: OpenItem[] }>(
    `{ recentActivity(limit: ${MAX_OPEN_ITEMS}, unresolvedOnly: true) {
      __typename ... on CommentActivity { ${fields} isReply } ... on SuggestionActivity { ${fields} }
    } }`,
  );
  return recentActivity;
}

// Changes to the daemon's list. `daemonEvents` then reports them.

export async function setDocumentPinned(id: string, pinned: boolean): Promise<void> {
  await query('mutation($id: ID!, $on: Boolean!) { setDocumentPinned(docId: $id, pinned: $on) { id } }', { id, on: pinned });
}

export async function setDocumentArchived(id: string, archived: boolean): Promise<void> {
  await query('mutation($id: ID!, $on: Boolean!) { setDocumentArchived(docId: $id, archived: $on) { id } }', { id, on: archived });
}

export async function setSyncPaused(id: string, paused: boolean): Promise<void> {
  await query('mutation($id: ID!, $on: Boolean!) { setDocumentSyncExcluded(docId: $id, excluded: $on) { id } }', { id, on: paused });
}

/** Say that a document no longer on disk is at `path` now, which is absolute
 *  or starts with `~/`. */
export async function relocateDocument(id: string, path: string): Promise<void> {
  await query('mutation($id: ID!, $path: String!) { relocateDocument(docId: $id, path: $path) { id } }', { id, path });
}

/** Take a document off the list. Its files stay. */
export async function forgetDocument(id: string): Promise<void> {
  await query('mutation($id: ID!) { forgetDocument(docId: $id) }', { id });
}

/**
 * Listen for changes to the daemon's documents, reconnecting when the socket
 * drops. Each connection starts with a `SUBSCRIBED` event. `onRefused`: the
 * server doesn't know this subscription; nothing more will arrive. `onDown`:
 * the connection dropped, or couldn't be made.
 * Returns a function that disconnects.
 */
export function subscribeDaemonEvents(
  onEvent: (event: DaemonEvent) => void,
  onRefused: (e: GraphqlError) => void,
  onDown?: () => void,
): () => void {
  const subscription = `subscription { daemonEvents { type documentId document { ${DOCUMENT_FIELDS} } } }`;
  const stop = keepSocketOpen({
    path: '/graphql',
    protocol: 'graphql-transport-ws',
    onOpen: socket => socket.send(JSON.stringify({ type: 'connection_init' })),
    onMessage: (data, socket) => {
      const message = data as { type: string; payload?: unknown };
      switch (message.type) {
        case 'connection_ack':
          socket.send(JSON.stringify({ id: '1', type: 'subscribe', payload: { query: subscription } }));
          break;
        case 'ping':
          socket.send(JSON.stringify({ type: 'pong' }));
          break;
        case 'next': {
          const payload = message.payload as { data?: { daemonEvents: DaemonEvent } | null; errors?: { message: string }[] };
          if (payload.data) onEvent(payload.data.daemonEvents);
          else refuse(payload.errors);
          break;
        }
        case 'error':
          refuse(message.payload as { message: string }[] | undefined);
          break;
        case 'complete':
          // The daemon is stopping. Closing leads to a new connection.
          socket.close();
          break;
      }
    },
    // A refused WebSocket doesn't say why. If it was for want of a session,
    // this request is refused too, and `apiFetch` notes it.
    onDown: () => {
      getCapabilities().catch(() => {});
      onDown?.();
    },
  });
  function refuse(errors?: { message: string }[]) {
    stop();
    onRefused(new GraphqlError(errors?.[0]?.message ?? 'subscription refused'));
  }
  return stop;
}
