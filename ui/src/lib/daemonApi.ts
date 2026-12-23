// The local daemon's GraphQL API (`/graphql`). `verso serve` and hosted
// servers don't have it; `getCapabilities` tells.
import { apiFetch, HttpError, readJson, UnreadableReplyError } from './api';
import { keepSocketOpen } from './liveSocket';

export interface ServerCapabilities {
  /** It lists the documents on this machine. */
  localDocuments: boolean;
  /** It syncs documents with their remotes by itself. */
  backgroundSync: boolean;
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
  state: 'ACTIVE' | 'COLD' | 'EXCLUDED' | 'MISSING';
  excluded: boolean;
  /** Null without a remote. */
  upload: 'ALLOWED' | 'HELD' | 'UNKNOWN_REMOTE' | 'KEPT_LOCAL' | 'OFF' | null;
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

export interface DaemonEvent {
  type: 'SUBSCRIBED' | 'DOCUMENT_ADDED' | 'DOCUMENT_UPDATED' | 'DOCUMENT_REMOVED' | 'EVENTS_MISSED';
  documentId: string | null;
  document: DaemonDocument | null;
}

const DOCUMENT_FIELDS = `id path displayPath shellPath title state excluded upload lastUsedAt remoteUrl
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

async function query<T>(text: string): Promise<T> {
  const res = await apiFetch('/graphql', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ query: text }),
  });
  if (!res.ok) throw new HttpError(res.status, `POST /graphql failed: ${res.status}`);
  const { data, errors } = await readJson<{ data?: T | null; errors?: { message: string; path?: unknown[] }[] }>(res);
  // An error with a path is from answering the query, such as an index that
  // can't be read just now. One without is about the query itself.
  if (errors?.[0]?.path?.length) throw new Error(`POST /graphql failed: ${errors[0].message}`);
  if (errors?.length || !data) throw new GraphqlError(errors?.[0]?.message ?? 'no data');
  return data;
}

/** What this server offers, or null if it has no daemon API. */
export async function getCapabilities(): Promise<ServerCapabilities | null> {
  try {
    const { capabilities } = await query<{ capabilities: ServerCapabilities }>(
      '{ capabilities { localDocuments backgroundSync } }',
    );
    return capabilities;
  } catch (e) {
    // `verso serve` answers 405, as it has only pages at such a path.
    const hasNone = e instanceof HttpError && (e.status === 404 || e.status === 405);
    if (hasNone || e instanceof UnreadableReplyError || e instanceof GraphqlError) return null;
    throw e;
  }
}

/** Every document the daemon knows, including those no longer on disk. */
export async function getDocuments(): Promise<DaemonDocument[]> {
  const { documents } = await query<{ documents: DaemonDocument[] }>(
    `{ documents(includeExcluded: true) { ${DOCUMENT_FIELDS} } }`,
  );
  return documents;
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
