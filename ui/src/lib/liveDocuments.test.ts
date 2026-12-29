import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { applyEvent, asWorkspaceDoc, followDocuments, listed, listOf, openItemHref, reviewCounts, syncStatusOf, timeAgo } from './liveDocuments';
import { getCapabilities, relocateDocument, type DaemonDocument, type DaemonEvent, type OpenItem } from './daemonApi';

const REMOTE = 'https://vso.example';

function docOf(over: Partial<DaemonDocument> = {}): DaemonDocument {
  return {
    id: 'a', path: '/Users/ann/notes/plan.md', displayPath: '~/notes/plan.md', shellPath: '/Users/ann/notes/plan.md', title: 'Plan', state: 'ACTIVE',
    excluded: false, pinned: false, pinnedByConfig: false, archived: false, upload: 'ALLOWED', lastUsedAt: '2026-01-02T00:00:00.000Z', remoteUrl: REMOTE,
    unresolvedCommentCount: 0, pendingSuggestionCount: 0, lastActivityAt: null,
    syncState: null, syncMessage: null, matchesRemote: false, syncing: false, syncError: null, ...over,
  };
}

describe('syncStatusOf', () => {
  it.each<[string, Partial<DaemonDocument>, string | undefined]>([
    ['no remote', { remoteUrl: null, upload: null }, undefined],
    ['archived', { archived: true, state: 'ARCHIVED' }, undefined],
    ['missing', { state: 'MISSING' }, undefined],
    ['never checked', {}, 'unchecked'],
    ['found the same without a sync', { matchesRemote: true }, 'synced'],
    ['synced', { matchesRemote: true, syncState: 'SYNCED' }, 'synced'],
    ['synced, with changes that stay here', { syncState: 'SYNCED', upload: 'HELD' }, 'not-uploaded'],
    ['changed since, or another remote', { syncState: 'SYNCED' }, 'unchecked'],
    ['auto_push off', { syncState: 'SYNCED', upload: 'OFF' }, 'not-uploaded'],
    ['kept local, remote never used', { upload: 'KEPT_LOCAL' }, 'not-uploaded'],
    ['running', { syncing: true, syncState: 'CONFLICT', syncError: 'x' }, 'syncing'],
    ['held back by edits', { syncState: 'REMOTE_AHEAD' }, 'remote-ahead'],
    ['conflict', { syncState: 'CONFLICT' }, 'conflict'],
    ['conflict, now unreachable', { syncState: 'CONFLICT', syncError: 'x' }, 'conflict'],
    ['conflict settled since', { syncState: 'CONFLICT', matchesRemote: true }, 'synced'],
    ['unreachable', { syncState: 'SYNCED', matchesRemote: true, syncError: 'x' }, 'offline'],
    ['excluded', { excluded: true, state: 'EXCLUDED', matchesRemote: true }, 'paused'],
    ['deleted from its server', { upload: 'DELETED', syncError: 'x', matchesRemote: true }, 'deleted'],
    ['never used remote', { upload: 'UNKNOWN_REMOTE' }, 'unknown-remote'],
  ])('%s', (_, over, kind) => {
    expect(syncStatusOf(docOf(over))?.kind).toBe(kind);
  });

  it('passes on what the daemon says to do about a conflict', () => {
    const syncMessage = "the remote's history is unrelated; run `verso merge --allow-unrelated plan.md 0123456789ab`";
    expect(syncStatusOf(docOf({ syncState: 'CONFLICT', syncMessage }))?.detail).toContain(syncMessage);
    expect(syncStatusOf(docOf({ syncState: 'REMOTE_AHEAD', syncMessage }))?.detail).toContain(syncMessage);
  });

  it.each<[Partial<DaemonDocument>, string]>([
    [{ excluded: true }, 'verso daemon include'],
    [{ upload: 'UNKNOWN_REMOTE' }, 'verso daemon allow'],
    [{ syncState: 'SYNCED', upload: 'HELD' }, 'verso daemon allow'],
    [{ syncState: 'SYNCED', upload: 'KEPT_LOCAL' }, 'verso daemon allow'],
    [{ upload: 'KEPT_LOCAL' }, 'verso daemon allow'],
    [{ syncState: 'SYNCED', upload: 'OFF' }, 'verso push'],
  ])('names the document in the command to run: %o', (over, command) => {
    const shellPath = "'/Users/ann/my notes/plan.md'";
    expect(syncStatusOf(docOf({ ...over, shellPath }))?.detail).toMatch(new RegExp(`${command} ${shellPath}$`));
  });

  it.each<[string, Partial<DaemonDocument>, string]>([
    ['synced', { matchesRemote: true }, 'is the same as on'],
    ['offline', { syncError: 'connection refused' }, 'connection refused'],
    ['conflict', { syncState: 'CONFLICT', syncMessage: 'run `verso merge plan.md 0123456789ab`' }, 'run `verso merge plan.md 0123456789ab`'],
    ['remote-ahead', { syncState: 'REMOTE_AHEAD', syncMessage: 'uncommitted edits' }, 'uncommitted edits'],
  ])('also says that uploads are not allowed when %s', (kind, over, known) => {
    for (const upload of ['KEPT_LOCAL', 'HELD'] as const) {
      const status = syncStatusOf(docOf({ ...over, upload }))!;
      expect(status.kind).toBe(kind);
      expect(status.detail).toContain(known);
      expect(status.detail).toMatch(/verso daemon allow \S+$/);
    }
    expect(syncStatusOf(docOf(over))!.detail).not.toContain('daemon allow');
  });

  it('says why a document is offline', () => {
    expect(syncStatusOf(docOf({ syncError: 'connection refused' }))?.detail).toContain('connection refused');
  });
});

it('lists documents latest first, as the daemon does', () => {
  const docs = [
    docOf({ id: 'never', lastUsedAt: null }),
    docOf({ id: 'old' }),
    docOf({ id: 'z', lastUsedAt: '2026-01-03T00:00:00.000Z' }),
    docOf({ id: 'b', lastUsedAt: '2026-01-03T00:00:00.000Z' }),
  ];
  expect(listed(docs).map(d => d.id)).toEqual(['b', 'z', 'old', 'never']);
});

it('keeps archived and missing documents in lists of their own', () => {
  expect(listOf(docOf({ state: 'EXCLUDED', excluded: true }))).toBe('documents');
  expect(listOf(docOf({ state: 'ARCHIVED', archived: true }))).toBe('archived');
  expect(listOf(docOf({ state: 'MISSING' }))).toBe('missing');
  expect(listOf(docOf({ state: 'MISSING', archived: true }))).toBe('archived');
});

const itemOf = (over: Partial<OpenItem> = {}): OpenItem => ({
  __typename: 'CommentActivity', id: 'c1', documentId: 'a', documentTitle: 'Plan', author: 'Ann',
  createdAt: '2026-01-02T00:00:00.000Z', snippet: 'Why?', isReply: false, ...over,
});

it('links to the comment or suggestion', () => {
  expect(openItemHref(itemOf())).toBe('/d/a#comment=c1');
  expect(openItemHref(itemOf({ __typename: 'SuggestionActivity', id: 's/1' }))).toBe('/d/a#suggestion=s%2F1');
});

it('applies events', () => {
  const event = (type: DaemonEvent['type'], id: string, document: DaemonDocument | null) => ({ type, documentId: id, document });
  const docs = new Map([['a', docOf()]]);
  applyEvent(docs, event('DOCUMENT_ADDED', 'b', docOf({ id: 'b' })));
  applyEvent(docs, event('DOCUMENT_UPDATED', 'a', docOf({ title: 'New' })));
  expect([...docs.values()].map(d => [d.id, d.title])).toEqual([['a', 'New'], ['b', 'Plan']]);
  applyEvent(docs, event('DOCUMENT_REMOVED', 'b', null));
  expect([...docs.keys()]).toEqual(['a']);
});

it('leaves out counts that are zero or unknown', () => {
  expect(reviewCounts(docOf({ unresolvedCommentCount: 1, pendingSuggestionCount: 2 }))).toEqual(['1 comment', '2 suggestions']);
  expect(reviewCounts(docOf({ unresolvedCommentCount: null, pendingSuggestionCount: 0 }))).toEqual([]);
});

it('describes a document as /api/workspace does', () => {
  expect(asWorkspaceDoc(docOf())).toEqual({ local_id: 'a', path: 'Users/ann/notes/plan', title: 'Plan', filename: 'plan.md', default: false });
});

it('says how long ago', () => {
  const now = Date.parse('2026-01-10T12:00:00Z');
  const ago = (minutes: number) => timeAgo(new Date(now - minutes * 60_000).toISOString(), now);
  expect([0.5, 5, 90, 30 * 60, 72 * 60].map(ago)).toEqual(['just now', '5 min ago', '1 h ago', 'yesterday', '3 days ago']);
  expect(ago(-5)).toBe('just now');
  expect(ago(30 * 24 * 60)).toContain('2025');
  expect(timeAgo('nonsense', now)).toBe('');
});

class FakeSocket {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;
  static all: FakeSocket[] = [];
  static get last() { return FakeSocket.all[FakeSocket.all.length - 1]; }
  readyState = FakeSocket.CONNECTING;
  sent: { type: string; id?: string }[] = [];
  onopen: (() => void) | null = null;
  onclose: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(public url: string, public protocol?: string) { FakeSocket.all.push(this); }
  send(text: string) { this.sent.push(JSON.parse(text)); }
  close() {
    if (this.readyState === FakeSocket.CLOSED) return;
    this.readyState = FakeSocket.CLOSED;
    this.onclose?.();
  }
  receive(message: unknown) { this.onmessage!({ data: JSON.stringify(message) }); }
  event(event: Partial<DaemonEvent>) {
    this.receive({ id: '1', type: 'next', payload: { data: { daemonEvents: { documentId: null, document: null, ...event } } } });
  }
  /** Open it, up to the first event. */
  subscribe() {
    this.readyState = FakeSocket.OPEN;
    this.onopen!();
    this.receive({ type: 'connection_ack' });
    this.event({ type: 'SUBSCRIBED' });
  }
}

const reply = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status });
const flush = () => vi.advanceTimersByTimeAsync(0);

describe('followDocuments', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    FakeSocket.all = [];
    vi.stubGlobal('WebSocket', FakeSocket);
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  function follow(answer: () => Promise<Response>) {
    const fetchMock = vi.fn(answer);
    vi.stubGlobal('fetch', fetchMock);
    const onChange = vi.fn();
    const onIncompatible = vi.fn();
    const onProblem = vi.fn();
    const stop = followDocuments(onChange, onIncompatible, onProblem);
    const titles = () => (onChange.mock.lastCall?.[0] as DaemonDocument[] | undefined)?.map(d => d.title);
    return { stop, onChange, onIncompatible, onProblem, fetchMock, titles };
  }
  const documents = (...docs: DaemonDocument[]) => async () => reply({ data: { documents: docs } });
  const update = (doc: DaemonDocument) => ({ type: 'DOCUMENT_UPDATED', documentId: doc.id, document: doc }) as const;

  it('fetches the list once subscribed, then applies events', async () => {
    const f = follow(documents(docOf()));
    expect(FakeSocket.last.protocol).toBe('graphql-transport-ws');
    expect(f.fetchMock).not.toHaveBeenCalled();
    FakeSocket.last.subscribe();
    await flush();
    expect(FakeSocket.last.sent.map(m => m.type)).toEqual(['connection_init', 'subscribe']);
    expect(f.titles()).toEqual(['Plan']);
    FakeSocket.last.event(update(docOf({ title: 'New' })));
    await vi.advanceTimersByTimeAsync(20);
    expect(f.titles()).toEqual(['New']);
    expect(f.fetchMock).toHaveBeenCalledTimes(1);
    f.stop();
  });

  it('shows a burst of events once', async () => {
    const f = follow(documents());
    FakeSocket.last.subscribe();
    await flush();
    f.onChange.mockClear();
    for (let i = 0; i < 100; i++) FakeSocket.last.event(update(docOf({ id: `d${i}` })));
    await vi.advanceTimersByTimeAsync(20);
    expect(f.onChange).toHaveBeenCalledTimes(1);
    expect(f.titles()).toHaveLength(100);

    FakeSocket.last.event(update(docOf()));
    f.stop();
    await vi.advanceTimersByTimeAsync(20);
    expect(f.onChange).toHaveBeenCalledTimes(1);
  });

  it('fetches the open items at first, and once after a burst of events', async () => {
    let open = [itemOf()];
    const fetchMock = vi.fn(async (_: string, init: RequestInit) => (init.body as string).includes('recentActivity')
      ? reply({ data: { recentActivity: open } })
      : reply({ data: { documents: [docOf()] } }));
    vi.stubGlobal('fetch', fetchMock);
    const onOpenItems = vi.fn();
    const stop = followDocuments(() => {}, () => {}, () => {}, onOpenItems);
    FakeSocket.last.subscribe();
    await vi.advanceTimersByTimeAsync(1000);
    expect(onOpenItems.mock.calls).toEqual([[open]]);

    // Resolved elsewhere.
    open = [];
    for (let i = 0; i < 10; i++) FakeSocket.last.event(update(docOf()));
    await vi.advanceTimersByTimeAsync(1000);
    expect(onOpenItems.mock.calls.slice(1)).toEqual([[[]]]);

    FakeSocket.last.event(update(docOf()));
    stop();
    await vi.advanceTimersByTimeAsync(1000);
    expect(onOpenItems).toHaveBeenCalledTimes(2);
  });

  it('reports that the open items cannot be fetched, and tries again', async () => {
    vi.spyOn(console, 'error').mockImplementation(() => {});
    let isDown = true;
    vi.stubGlobal('fetch', vi.fn(async (_: string, init: RequestInit) => {
      if (!(init.body as string).includes('recentActivity')) return reply({ data: { documents: [docOf()] } });
      if (isDown) throw new TypeError('Failed to fetch');
      return reply({ data: { recentActivity: [] } });
    }));
    const [onOpenItems, onOpenItemsProblem] = [vi.fn(), vi.fn()];
    const stop = followDocuments(() => {}, () => {}, () => {}, onOpenItems, onOpenItemsProblem);
    FakeSocket.last.subscribe();
    await vi.advanceTimersByTimeAsync(1000);
    expect(onOpenItemsProblem).toHaveBeenCalledTimes(1);
    expect(onOpenItems).not.toHaveBeenCalled();
    isDown = false;
    await vi.advanceTimersByTimeAsync(3000);
    expect(onOpenItems.mock.calls).toEqual([[[]]]);
    expect(onOpenItemsProblem).toHaveBeenCalledTimes(1);
    stop();
  });

  it("doesn't lose an event that arrives while the list is fetched", async () => {
    let answer!: (r: Response) => void;
    const f = follow(() => new Promise(resolve => { answer = resolve; }));
    FakeSocket.last.subscribe();
    FakeSocket.last.event(update(docOf({ title: 'New' })));
    expect(f.onChange).not.toHaveBeenCalled();
    answer(reply({ data: { documents: [docOf()] } }));
    await flush();
    expect(f.titles()).toEqual(['New']);
    f.stop();
  });

  it.each([
    ['the socket drops', async () => {
      FakeSocket.last.close();
      await vi.advanceTimersByTimeAsync(1000);
      expect(FakeSocket.all).toHaveLength(2);
      FakeSocket.last.subscribe();
    }],
    ['the subscription ends', async () => {
      FakeSocket.last.receive({ id: '1', type: 'complete' });
      await vi.advanceTimersByTimeAsync(1000);
      FakeSocket.last.subscribe();
    }],
    ['events were missed', async () => FakeSocket.last.event({ type: 'EVENTS_MISSED' })],
  ])('fetches the list again after %s', async (_, happen) => {
    let title = 'Plan';
    const f = follow(async () => reply({ data: { documents: [docOf({ title })], capabilities: {} } }));
    FakeSocket.last.subscribe();
    await flush();
    title = 'Changed meanwhile';
    await happen();
    await flush();
    expect(f.titles()).toEqual(['Changed meanwhile']);
    f.stop();
  });

  it('tries again when the list cannot be fetched', async () => {
    vi.spyOn(console, 'error').mockImplementation(() => {});
    let isDown = true;
    const f = follow(async () => {
      if (isDown) throw new TypeError('Failed to fetch');
      return reply({ data: { documents: [docOf()] } });
    });
    FakeSocket.last.subscribe();
    await vi.advanceTimersByTimeAsync(20_000);
    expect(f.onChange).not.toHaveBeenCalled();
    isDown = false;
    await vi.advanceTimersByTimeAsync(2000);
    expect(f.titles()).toEqual(['Plan']);
    f.stop();
  });

  it("keeps trying when the daemon can't answer just now", async () => {
    vi.spyOn(console, 'error').mockImplementation(() => {});
    let isBroken = true;
    const f = follow(async () => isBroken
      ? reply({ data: null, errors: [{ message: 'failed to read the document index', path: ['documents'] }] })
      : reply({ data: { documents: [docOf()] } }));
    FakeSocket.last.subscribe();
    await flush();
    expect(f.onProblem).toHaveBeenCalled();
    expect(f.onIncompatible).not.toHaveBeenCalled();
    isBroken = false;
    await vi.advanceTimersByTimeAsync(2000);
    expect(f.titles()).toEqual(['Plan']);
    f.stop();
  });

  it('stops when the daemon refuses the query or the subscription', async () => {
    const f = follow(async () => reply({ data: null, errors: [{ message: 'Unknown field' }] }));
    FakeSocket.last.subscribe();
    await flush();
    expect(f.onIncompatible).toHaveBeenCalledTimes(1);

    const g = follow(documents());
    FakeSocket.last.receive({ id: '1', type: 'error', payload: [{ message: 'Unknown field' }] });
    await vi.advanceTimersByTimeAsync(60_000);
    expect(g.onIncompatible).toHaveBeenCalledTimes(1);
    expect(FakeSocket.all).toHaveLength(2);
  });

  it('is quiet once stopped', async () => {
    const f = follow(documents(docOf()));
    FakeSocket.last.subscribe();
    f.stop();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(f.onChange).not.toHaveBeenCalled();
    expect(FakeSocket.all).toHaveLength(1);
  });
});

it("passes on the daemon's reason for refusing a change", async () => {
  const fetchMock = vi.fn(async (_: string, _init: RequestInit) => reply({ data: null, errors: [{ message: 'no store found', path: ['relocateDocument'] }] }));
  vi.stubGlobal('fetch', fetchMock);
  await expect(relocateDocument('a', '~/"x".md')).rejects.toThrow(/^no store found$/);
  expect(JSON.parse(fetchMock.mock.calls[0][1].body as string).variables).toEqual({ id: 'a', path: '~/"x".md' });
  vi.unstubAllGlobals();
});

describe('getCapabilities', () => {
  afterEach(() => vi.unstubAllGlobals());
  const answering = (res: () => Response) => { vi.stubGlobal('fetch', async () => res()); return getCapabilities(); };

  it('returns what the daemon offers', async () => {
    const capabilities = { localDocuments: true, backgroundSync: true, documentControls: true };
    expect(await answering(() => reply({ data: { capabilities } }))).toEqual(capabilities);
  });

  it('is null on a server without the API', async () => {
    expect(await answering(() => new Response('', { status: 405 }))).toBeNull();
    expect(await answering(() => new Response('<!doctype html>'))).toBeNull();
  });

  it('is null on `verso serve`, which has only the document API', async () => {
    const message = 'Unknown field "localDocuments" on type "ServerCapabilities".';
    const errors = [{ message, locations: [{ line: 1, column: 18 }] }];
    expect(await answering(() => reply({ data: null, errors }))).toBeNull();
  });

  it("fails when the server can't answer now", async () => {
    await expect(answering(() => reply({}, 401))).rejects.toThrow('401');
    await expect(answering(() => reply({}, 500))).rejects.toThrow('500');
  });
});
