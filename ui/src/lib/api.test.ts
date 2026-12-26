import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { get } from 'svelte/store';
import { AuthorChangedError, DiskConflictError, DocumentFullError, HttpError, NoRemoteError, RateLimitedError, StaleRevisionError, StorageFullError, acceptSuggestion, connectWS, getRevision, getSuggestions, getWorkspaceDocs, postComment, postDoc, postDocEdits, postPush, postSuggestion, rejectSuggestion, resolveComment, revisionImageBase, writeErrorMessage } from './api';
import type { WriteIdentity } from './api';
import { connectionStatus, currentDocId, doc as openDoc, signedOutOf } from './stores';
import type { Doc, DocAuthor } from './types';

/** Mock the push, with the share check before it answering "has a remote". */
function mockPush(status: number, body: string) {
  const fetchMock = vi.fn(async (_url: string, init?: RequestInit) =>
    init?.method === 'POST'
      ? new Response(body, { status })
      : new Response(JSON.stringify({ shared: true }), { status: 200 }));
  vi.stubGlobal('fetch', fetchMock);
  return fetchMock;
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe('revisionImageBase', () => {
  const doc = { local_id: 'Ab3xYz09QrSt', path: 'a/plan' } as Doc;

  it('is the document’s own address, also for a page at the root', () => {
    const own = { prefix: '/d/Ab3xYz09QrSt', path: 'a/plan' };
    expect(revisionImageBase(null, doc)).toEqual(own);
    expect(revisionImageBase('Ab3xYz09QrSt', doc)).toEqual(own);
  });

  it('is the hosted document’s address, whatever its server sends', async () => {
    vi.stubGlobal('__VERSO_API__', '/d/hosted');
    vi.resetModules();
    const hosted = await import('./api');
    expect(hosted.revisionImageBase(null, doc)).toBe('/d/hosted');
    vi.resetModules();
  });
});

describe('a write when another author is configured by now', () => {
  const author = (id: string, name: string): DocAuthor => ({
    id, name, email: `${name}@example.com`, source: 'git', source_name: 'git config', document_config: '.verso.d/config.toml',
  });
  const [alice, bob] = [author('a1', 'alice'), author('b2', 'bob')];
  const shown: WriteIdentity = { id: 'a1', name: 'alice', email: 'alice@example.com', configured: true };
  const writes: [string, (docId: string) => Promise<unknown>][] = [
    ['postDoc', id => postDoc('x', 'r1', shown, undefined, id)],
    ['postDocEdits', id => postDocEdits('r1', [], 'm', shown, id)],
    ['postComment', id => postComment('hi', undefined, undefined, undefined, shown, { docId: id })],
    ['postSuggestion', id => postSuggestion('x', {} as never, shown, {}, id)],
    ['acceptSuggestion', id => acceptSuggestion('s', id, shown)],
    ['rejectSuggestion', id => rejectSuggestion('s', id, shown)],
    ['resolveComment', id => resolveComment('c', shown, id)],
  ];

  function refuse() {
    const answer = JSON.stringify({ error: 'x', code: 'AUTHOR_CHANGED', author: bob });
    const fetchMock = vi.fn(async (_url: string, _init: RequestInit) => new Response(answer, { status: 409 }));
    vi.stubGlobal('fetch', fetchMock);
    openDoc.set({ content: '', head: 'r1', filename: 'd.md', title: 'd', author: alice });
    return fetchMock;
  }

  afterEach(() => {
    openDoc.set(null);
    currentDocId.set(null);
  });

  it.each(writes)('%s says who is shown, and shows the new author when refused', async (_name, write) => {
    const fetchMock = refuse();
    currentDocId.set('d1');
    const error = await write('d1').catch((e: unknown) => e);
    expect(error).toBeInstanceOf(AuthorChangedError);
    expect((error as Error).message).toContain('bob <bob@example.com>, from git config');
    expect(new Headers(fetchMock.mock.calls[0][1].headers).get('X-Verso-Shown-Author')).toBe('a1');
    expect(get(openDoc)?.author).toEqual(bob);
  });

  it('leaves another document that was opened meanwhile alone', async () => {
    refuse();
    currentDocId.set('d2');
    await expect(resolveComment('c', shown, 'd1')).rejects.toBeInstanceOf(AuthorChangedError);
    expect(get(openDoc)?.author).toEqual(alice);
  });

  it('says nothing about it to a hosted server', async () => {
    const fetchMock = refuse();
    vi.stubGlobal('__VERSO_API__', '/d/hosted');
    vi.resetModules();
    const hosted = await import('./api');
    await hosted.resolveComment('c', shown).catch(() => {});
    expect(new Headers(fetchMock.mock.calls[0][1].headers).has('X-Verso-Shown-Author')).toBe(false);
    vi.resetModules();
  });
});

describe('getRevision', () => {
  function mockFetch() {
    const fetchMock = vi.fn(async () => new Response(JSON.stringify({ rev_id: 'abc', content: 'x' }), { status: 200 }));
    vi.stubGlobal('fetch', fetchMock);
    return fetchMock;
  }

  it('uses the unprefixed route without a document ID', async () => {
    const fetchMock = mockFetch();
    await getRevision('abc');
    expect(fetchMock).toHaveBeenCalledWith('/api/revisions/abc');
  });

  it('falls back to the unprefixed route for an empty ID', async () => {
    const fetchMock = mockFetch();
    await getRevision('abc', '');
    await getRevision('abc', null);
    expect(fetchMock).toHaveBeenNthCalledWith(1, '/api/revisions/abc');
    expect(fetchMock).toHaveBeenNthCalledWith(2, '/api/revisions/abc');
  });

  it('uses the routes under /d/<id> for a local ID', async () => {
    const fetchMock = mockFetch();
    await getRevision('abc', 'Ab3xYz09QrSt');
    expect(fetchMock).toHaveBeenCalledWith('/d/Ab3xYz09QrSt/api/revisions/abc');
  });

  it('names the route in the error', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('', { status: 404 })));
    await expect(getRevision('abc', 'nope')).rejects.toThrow('GET /d/nope/api/revisions/abc failed: 404');
  });
});

describe('suggestion routes', () => {
  function mockFetch() {
    const fetchMock = vi.fn(async () => new Response(JSON.stringify([]), { status: 200 }));
    vi.stubGlobal('fetch', fetchMock);
    return fetchMock;
  }
  const urls = (fetchMock: ReturnType<typeof mockFetch>) =>
    fetchMock.mock.calls.map(c => (c as unknown as [string])[0]);
  const anchor = { rev: 'r', start: 0, end: 1, exact: 'a', prefix: '', suffix: '' };

  it('uses the unprefixed routes without a document ID', async () => {
    const fetchMock = mockFetch();
    await getSuggestions();
    await getSuggestions(null);
    await postSuggestion('b', anchor);
    await acceptSuggestion('s1');
    await rejectSuggestion('s1', null);
    expect(urls(fetchMock)).toEqual([
      '/api/suggestions',
      '/api/suggestions',
      '/api/suggestions',
      '/api/suggestions/s1/accept',
      '/api/suggestions/s1/reject',
    ]);
  });

  it('uses the routes under /d/<id> for a local ID', async () => {
    const fetchMock = mockFetch();
    await getSuggestions('Ab3xYz09QrSt');
    await postSuggestion('b', anchor, undefined, {}, 'Ab3xYz09QrSt');
    await acceptSuggestion('s1', 'Ab3xYz09QrSt');
    await rejectSuggestion('s1', 'Ab3xYz09QrSt');
    expect(urls(fetchMock)).toEqual([
      '/d/Ab3xYz09QrSt/api/suggestions',
      '/d/Ab3xYz09QrSt/api/suggestions',
      '/d/Ab3xYz09QrSt/api/suggestions/s1/accept',
      '/d/Ab3xYz09QrSt/api/suggestions/s1/reject',
    ]);
  });
});

describe('postPush', () => {
  it('returns the share URL on success', async () => {
    mockPush(200, JSON.stringify({ url: 'https://vso.pub/d/abc' }));
    await expect(postPush()).resolves.toEqual({ url: 'https://vso.pub/d/abc' });
  });

  it('checks for a remote and pushes when there is one', async () => {
    const fetchMock = mockPush(200, JSON.stringify({ url: 'https://vso.pub/d/abc' }));
    await postPush('Ab3xYz09QrSt');
    expect(fetchMock).toHaveBeenNthCalledWith(1, '/d/Ab3xYz09QrSt/api/share');
    expect(fetchMock).toHaveBeenNthCalledWith(2, '/d/Ab3xYz09QrSt/api/push', { method: 'POST' });
  });

  it('does not push a document with no remote', async () => {
    const fetchMock = vi.fn(async () =>
      new Response(JSON.stringify({ shared: false, command: "verso share 'my doc.md'" }), { status: 200 }));
    vi.stubGlobal('fetch', fetchMock);
    const err = await postPush().catch((e) => e);
    expect(err).toBeInstanceOf(NoRemoteError);
    expect(err.command).toBe("verso share 'my doc.md'");
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock).toHaveBeenCalledWith('/api/share');
  });

  it('pushes anyway when the share check is unavailable', async () => {
    // An older server answers /api/share with the SPA's index.html.
    const fetchMock = vi.fn(async (_url: string, init?: RequestInit) =>
      init?.method === 'POST'
        ? new Response(JSON.stringify({ url: 'https://vso.pub/d/abc' }), { status: 200 })
        : new Response('<!doctype html>', { status: 200 }));
    vi.stubGlobal('fetch', fetchMock);
    await expect(postPush()).resolves.toEqual({ url: 'https://vso.pub/d/abc' });
  });

  it('throws NoRemoteError when the push finds no remote', async () => {
    mockPush(409, JSON.stringify({
      code: 'no_remote',
      error: 'this document has no remote',
      command: "verso share 'my doc.md'",
    }));
    const err = await postPush().catch((e) => e);
    expect(err).toBeInstanceOf(NoRemoteError);
    expect(err.message).toBe('this document has no remote');
    expect(err.command).toBe("verso share 'my doc.md'");
  });

  it('leaves the command null when the server omits it', async () => {
    mockPush(409, JSON.stringify({ code: 'no_remote', error: 'this document has no remote' }));
    const err = await postPush().catch((e) => e);
    expect(err).toBeInstanceOf(NoRemoteError);
    expect(err.command).toBeNull();
  });

  it('throws a plain Error with the server message on other failures', async () => {
    mockPush(500, JSON.stringify({ error: 'failed to reach server' }));
    const err = await postPush().catch((e) => e);
    expect(err).not.toBeInstanceOf(NoRemoteError);
    expect(err.message).toBe('failed to reach server');
  });

  it('falls back to the status code when the body is not JSON', async () => {
    mockPush(502, 'Bad Gateway');
    const err = await postPush().catch((e) => e);
    expect(err).not.toBeInstanceOf(NoRemoteError);
    expect(err.message).toBe('POST /api/push failed: 502');
  });
});

describe('connectWS status', () => {
  class FakeSocket {
    static CONNECTING = 0;
    static OPEN = 1;
    static CLOSING = 2;
    static CLOSED = 3;
    static last: FakeSocket | null = null;
    static created = 0;
    readyState = FakeSocket.CONNECTING;
    onopen: (() => void) | null = null;
    onclose: (() => void) | null = null;
    onmessage: ((e: { data: string }) => void) | null = null;
    onerror: (() => void) | null = null;
    constructor(readonly url: string) { FakeSocket.last = this; FakeSocket.created++; }
    close() {}
    open() { this.readyState = FakeSocket.OPEN; this.onopen?.(); }
    drop() { this.readyState = FakeSocket.CLOSED; this.onclose?.(); }
  }

  let visibility: DocumentVisibilityState = 'visible';

  beforeEach(() => {
    FakeSocket.last = null;
    FakeSocket.created = 0;
    visibility = 'visible';
    vi.spyOn(document, 'visibilityState', 'get').mockImplementation(() => visibility);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it('opens the socket of the document it is given', () => {
    vi.stubGlobal('WebSocket', FakeSocket);
    connectWS(() => {})();
    expect(new URL(FakeSocket.last!.url).pathname).toBe('/api/ws');
    connectWS(() => {}, undefined, 'Ab3xYz09QrSt')();
    expect(new URL(FakeSocket.last!.url).pathname).toBe('/d/Ab3xYz09QrSt/api/ws');
  });

  it("doesn't read as offline while switching to another document's socket", () => {
    vi.stubGlobal('WebSocket', FakeSocket);
    const stop = connectWS(() => {});
    FakeSocket.last!.open();
    stop();
    const stopNext = connectWS(() => {}, undefined, 'Ab3xYz09QrSt');
    expect(get(connectionStatus)).toBe('connecting');
    stopNext();
  });

  /** Connect, open, then drop the socket a few times so the backoff grows. */
  function connectThenDrop(onReconnect = vi.fn()) {
    vi.useFakeTimers();
    vi.stubGlobal('WebSocket', FakeSocket);
    const stop = connectWS(() => {}, onReconnect);
    FakeSocket.last!.open();
    FakeSocket.last!.drop();
    for (let i = 0; i < 3; i++) {
      vi.runOnlyPendingTimers();
      FakeSocket.last!.drop();
    }
    return { stop, onReconnect };
  }

  it('reconnects at once when the network comes back, skipping the backoff wait', () => {
    const { stop, onReconnect } = connectThenDrop();
    const before = FakeSocket.created;
    window.dispatchEvent(new Event('online'));
    expect(FakeSocket.created).toBe(before + 1);
    FakeSocket.last!.open();
    expect(get(connectionStatus)).toBe('connected');
    expect(onReconnect).toHaveBeenCalledTimes(1);
    // The pending backoff timer was cancelled: no second socket later.
    vi.runOnlyPendingTimers();
    expect(FakeSocket.created).toBe(before + 1);
    stop();
  });

  it('reconnects at once when the tab becomes visible, not while it is hidden', () => {
    const { stop } = connectThenDrop();
    const before = FakeSocket.created;
    visibility = 'hidden';
    document.dispatchEvent(new Event('visibilitychange'));
    expect(FakeSocket.created).toBe(before);
    visibility = 'visible';
    document.dispatchEvent(new Event('visibilitychange'));
    expect(FakeSocket.created).toBe(before + 1);
    stop();
  });

  it('leaves an open or opening socket alone', () => {
    vi.useFakeTimers();
    vi.stubGlobal('WebSocket', FakeSocket);
    const stop = connectWS(() => {});
    window.dispatchEvent(new Event('online'));
    expect(FakeSocket.created).toBe(1);
    FakeSocket.last!.open();
    window.dispatchEvent(new Event('online'));
    document.dispatchEvent(new Event('visibilitychange'));
    expect(FakeSocket.created).toBe(1);
    stop();
  });

  it('ignores the close of a socket it already replaced', () => {
    vi.useFakeTimers();
    vi.stubGlobal('WebSocket', FakeSocket);
    const stop = connectWS(() => {});
    const first = FakeSocket.last!;
    first.open();
    // Still closing when the network comes back.
    first.readyState = FakeSocket.CLOSING;
    window.dispatchEvent(new Event('online'));
    expect(FakeSocket.created).toBe(2);
    FakeSocket.last!.open();
    first.drop();
    expect(get(connectionStatus)).toBe('connected');
    vi.runOnlyPendingTimers();
    expect(FakeSocket.created).toBe(2);
    stop();
  });

  it('stops listening for online and visibility once torn down', () => {
    const { stop } = connectThenDrop();
    stop();
    const before = FakeSocket.created;
    window.dispatchEvent(new Event('online'));
    document.dispatchEvent(new Event('visibilitychange'));
    expect(FakeSocket.created).toBe(before);
  });

  it('shows reconnecting for a blip, then offline after repeated failures, and connected again on open', () => {
    vi.useFakeTimers();
    vi.stubGlobal('WebSocket', FakeSocket);
    const stop = connectWS(() => {});
    FakeSocket.last!.onopen!();
    expect(get(connectionStatus)).toBe('connected');

    FakeSocket.last!.onclose!();
    expect(get(connectionStatus)).toBe('reconnecting');
    for (let i = 0; i < 3; i++) {
      vi.runOnlyPendingTimers();
      FakeSocket.last!.onclose!();
    }
    expect(get(connectionStatus)).toBe('disconnected');

    vi.runOnlyPendingTimers();
    FakeSocket.last!.onopen!();
    expect(get(connectionStatus)).toBe('connected');
    FakeSocket.last!.onclose!();
    expect(get(connectionStatus)).toBe('reconnecting');
    stop();
  });
});

describe('postDoc', () => {
  function mockSave() {
    const fetchMock = vi.fn(async () => new Response(JSON.stringify({
      rev_id: 'r2', content_hash: 'h', content: 'x', merge: null,
    }), { status: 200 }));
    vi.stubGlobal('fetch', fetchMock);
    return fetchMock;
  }

  function sent(fetchMock: ReturnType<typeof mockSave>) {
    const init = (fetchMock.mock.calls[0] as unknown as [string, RequestInit])[1];
    return { body: JSON.parse(init.body as string), headers: init.headers as Record<string, string> };
  }

  it('sends the trimmed commit message and identity', async () => {
    const fetchMock = mockSave();
    await postDoc('x', 'r1', { name: 'Dana Writer', email: 'dana@example.com' }, '  Fix intro ');
    const { body, headers } = sent(fetchMock);
    expect(body).toEqual({
      content: 'x', base_rev: 'r1', message: 'Fix intro',
      author_name: 'Dana Writer', author_email: 'dana@example.com',
    });
    expect(headers).toEqual({ 'Content-Type': 'application/json', 'X-Verso-Shown-Author': 'none' });
  });

  it('sends the configured author, who can be gone from the config by now', async () => {
    const fetchMock = mockSave();
    await postDoc('x', 'r1', { name: '李雷', email: 'li@example.com', configured: true });
    expect(sent(fetchMock).body).toEqual({
      content: 'x', base_rev: 'r1', author_name: '李雷', author_email: 'li@example.com',
    });
  });

  it('omits a blank message so the server records its default', async () => {
    const fetchMock = mockSave();
    await postDoc('x', null, undefined, '   ');
    expect(sent(fetchMock).body).toEqual({ content: 'x' });
  });

  it('sends the base content the edit started from', async () => {
    const fetchMock = mockSave();
    await postDoc('x2', 'r1', undefined, undefined, null, { baseContent: 'x' });
    expect(sent(fetchMock).body).toEqual({ content: 'x2', base_rev: 'r1', base_content: 'x' });
  });

  it('sends the disk content the user chose to overwrite', async () => {
    const fetchMock = mockSave();
    await postDoc('x2', 'r1', undefined, undefined, null, { baseContent: 'x', overwriteDisk: 'on disk' });
    expect(sent(fetchMock).body).toEqual({ content: 'x2', base_rev: 'r1', base_content: 'x', overwrite_disk: 'on disk' });
  });

  it('throws DiskConflictError with the file on disk when the save overlaps a disk edit', async () => {
    mockPush(409, JSON.stringify({ error: 'conflict', code: 'WORKING_COPY_CONFLICT', head: 'r1', content: 'on disk' }));
    const err = await postDoc('x', 'r1', undefined, undefined, null, { baseContent: 'x0' }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(DiskConflictError);
    expect((err as DiskConflictError).content).toBe('on disk');
    expect((err as DiskConflictError).head).toBe('r1');
    expect((err as DiskConflictError).reason).toBe('overlap');
  });

  it('passes on why a disk conflict could not be merged', async () => {
    mockPush(409, JSON.stringify({ code: 'WORKING_COPY_CONFLICT', reason: 'uncommitted', head: 'r2', content: 'on disk' }));
    const err = await postDoc('x', 'r1', undefined, undefined, null, { baseContent: 'x0' }).catch((e: unknown) => e);
    expect((err as DiskConflictError).reason).toBe('uncommitted');
  });

  it('passes on that too many lines changed to merge', async () => {
    mockPush(409, JSON.stringify({ code: 'WORKING_COPY_CONFLICT', reason: 'whole_document', head: 'r1', content: 'on disk' }));
    const err = await postDoc('x', 'r1', undefined, undefined, null, { baseContent: 'x0' }).catch((e: unknown) => e);
    expect((err as DiskConflictError).reason).toBe('whole_document');
  });

  it('passes on a file that kept changing during the save', async () => {
    mockPush(409, JSON.stringify({ code: 'WORKING_COPY_CONFLICT', reason: 'changing', head: 'r2', content: 'on disk' }));
    const err = await postDoc('x', 'r1', undefined, undefined, null, { baseContent: 'x0' }).catch((e: unknown) => e);
    expect((err as DiskConflictError).reason).toBe('changing');
  });

  it('throws a plain 409 HttpError for other conflicts', async () => {
    mockPush(409, 'Conflict');
    const err = await postDoc('x', 'r1').catch((e: unknown) => e);
    expect(err).toBeInstanceOf(HttpError);
    expect(err).not.toBeInstanceOf(DiskConflictError);
  });

  it("throws the server's error text for a failed save", async () => {
    const error = 'failed to read asset: assets/small.png';
    mockPush(500, JSON.stringify({ error }));
    await expect(postDoc('x', 'r1')).rejects.toThrow(error);
    await expect(postDoc('x', 'r1')).rejects.toMatchObject({ status: 500, reason: error });
  });

  it('falls back to the status when a failed save has no error text', async () => {
    mockPush(500, 'Internal Server Error');
    await expect(postDoc('x', 'r1')).rejects.toThrow('POST /api/doc failed: 500');
    await expect(postDoc('x', 'r1')).rejects.toMatchObject({ status: 500, reason: null });
  });
});

describe('write identity', () => {
  const anchor = { rev: 'r', start: 0, end: 1, exact: 'x', prefix: '', suffix: '' };

  // `new Headers` throws on a value outside Latin-1, as a real fetch would.
  it.each([
    ['postDoc', (who: WriteIdentity) => postDoc('x', 'r1', who)],
    ['postDocEdits', (who: WriteIdentity) => postDocEdits('r1', [{ anchor, replacement: 'y' }], 'm', who)],
    ['postComment', (who: WriteIdentity) => postComment('hi', undefined, undefined, undefined, who)],
    ['postSuggestion', (who: WriteIdentity) => postSuggestion('y', anchor, who)],
    ['acceptSuggestion', (who: WriteIdentity) => acceptSuggestion('s1', null, who)],
    ['rejectSuggestion', (who: WriteIdentity) => rejectSuggestion('s1', null, who)],
    ['resolveComment', (who: WriteIdentity) => resolveComment('c1', who)],
  ])('%s sends a non-ASCII name in the body', async (_, call) => {
    const fetchMock = vi.fn(async (_url: string, init: RequestInit) => {
      new Headers(init.headers);
      return new Response('{}', { status: 200 });
    });
    vi.stubGlobal('fetch', fetchMock);
    for (const name of ['李雷', 'José']) {
      await call({ name, email: 'li@example.com' });
      const init = fetchMock.mock.lastCall![1];
      expect(JSON.parse(init.body as string)).toMatchObject({ author_name: name, author_email: 'li@example.com' });
      expect(new Headers(init.headers).get('Content-Type')).toBe('application/json');
    }
  });
});

describe('document full', () => {
  const message = 'Document is full: this server allows 2 revisions per document and this change would bring it to 3. Run `verso pack` to export it with full history.';
  const full = () => new Response(JSON.stringify({ error: message, code: 'DOCUMENT_FULL' }), { status: 413 });

  it.each([
    ['postDoc', () => postDoc('x', 'r1')],
    ['postComment', () => postComment('hi')],
    ['postSuggestion', () => postSuggestion('y', { rev: 'r', start: 0, end: 1, exact: 'x', prefix: '', suffix: '' })],
    ['acceptSuggestion', () => acceptSuggestion('s1')],
    ['rejectSuggestion', () => rejectSuggestion('s1')],
    ['resolveComment', () => resolveComment('c1')],
  ])('%s throws DocumentFullError with the server message', async (_, call) => {
    vi.stubGlobal('fetch', vi.fn(async () => full()));
    const err = await call().catch((e: unknown) => e);
    expect(err).toBeInstanceOf(DocumentFullError);
    expect((err as DocumentFullError).status).toBe(413);
    expect((err as Error).message).toBe(message);
    expect(writeErrorMessage(err, 'Failed.')).toBe(message);
  });

  it.each([
    ['postDoc', () => postDoc('x', 'r1')],
    ['postComment', () => postComment('hi')],
    ['resolveComment', () => resolveComment('c1')],
  ])('%s throws RateLimitedError with the server message on 429', async (_, call) => {
    const limited = 'rate limited: too many writes from your address; try again in 30 seconds';
    vi.stubGlobal('fetch', vi.fn(async () => new Response(
      JSON.stringify({ error: limited, code: 'RATE_LIMITED', retry_after: 30 }),
      { status: 429, headers: { 'Retry-After': '30' } },
    )));
    const err = await call().catch((e: unknown) => e);
    expect(err).toBeInstanceOf(RateLimitedError);
    expect((err as RateLimitedError).status).toBe(429);
    expect(writeErrorMessage(err, 'Failed.')).toBe(limited);
  });

  it.each([
    ['postDoc', () => postDoc('x', 'r1')],
    ['postComment', () => postComment('hi')],
    ['postSuggestion', () => postSuggestion('y', { rev: 'r', start: 0, end: 1, exact: 'x', prefix: '', suffix: '' })],
    ['acceptSuggestion', () => acceptSuggestion('s1')],
    ['rejectSuggestion', () => rejectSuggestion('s1')],
    ['resolveComment', () => resolveComment('c1')],
  ])('%s throws StorageFullError with the server message on 507', async (_, call) => {
    const out = 'This server is out of storage and is read-only for now. Reading documents still works, and `verso pack` still exports a local copy.';
    vi.stubGlobal('fetch', vi.fn(async () => new Response(
      JSON.stringify({ error: out, code: 'STORAGE_FULL' }),
      { status: 507 },
    )));
    const err = await call().catch((e: unknown) => e);
    expect(err).toBeInstanceOf(StorageFullError);
    expect(err).toBeInstanceOf(DocumentFullError);
    expect((err as StorageFullError).status).toBe(507);
    expect(writeErrorMessage(err, 'Failed.')).toBe(out);
  });

  it('treats a 413 without the code as an ordinary error', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('too large', { status: 413 })));
    const err = await postComment('hi').catch((e: unknown) => e);
    expect(err).toBeInstanceOf(HttpError);
    expect(err).not.toBeInstanceOf(DocumentFullError);
    expect(writeErrorMessage(err, 'Failed.')).toBe('Failed.');
  });
});

describe('from_rev on anchored writes', () => {
  const anchor = { rev: 'r1', start: 0, end: 1, exact: 'x', prefix: '', suffix: '' };

  it('sends from_rev for comments and suggestions', async () => {
    const bodies: any[] = [];
    vi.stubGlobal('fetch', vi.fn(async (_u: string, init: RequestInit) => {
      bodies.push(JSON.parse(init.body as string));
      return new Response('{}', { status: 201 });
    }));
    await postComment('hi', anchor, undefined, undefined, undefined, { fromRev: 'r1' });
    await postSuggestion('y', anchor, undefined, { fromRev: 'r1' });
    expect(bodies.map(b => b.from_rev)).toEqual(['r1', 'r1']);
  });

  it('raises StaleRevisionError on a stale_revision 409', async () => {
    vi.stubGlobal('fetch', vi.fn(async () =>
      new Response(JSON.stringify({ error: 'stale_revision', head: 'r2' }), { status: 409 })));
    const err = await postComment('hi', anchor, undefined, undefined, undefined, { fromRev: 'r1' }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(StaleRevisionError);
    expect((err as StaleRevisionError).head).toBe('r2');
    expect(err).toBeInstanceOf(HttpError);
  });

  it('keeps a CAS-exhausted 409 as a plain HttpError', async () => {
    vi.stubGlobal('fetch', vi.fn(async () =>
      new Response(JSON.stringify({ error: 'concurrent writers (CAS exhausted)' }), { status: 409 })));
    const err = await postComment('hi', anchor, undefined, undefined, undefined, { fromRev: 'r1' }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(HttpError);
    expect(err).not.toBeInstanceOf(StaleRevisionError);
  });
});

describe('signed out of the local server', () => {
  const answer = (status: number, body: unknown) =>
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify(body), { status })));

  afterEach(() => signedOutOf.set(null));

  it.each(['daemon', 'serve'] as const)('is noted on a 401 from %s, until a request works', async (kind) => {
    answer(401, { error: 'no', code: 'UNAUTHORIZED', kind });
    await expect(getWorkspaceDocs()).rejects.toThrow('401');
    expect(get(signedOutOf)).toBe(kind);

    // Other failures say nothing about the session.
    answer(500, {});
    await expect(getWorkspaceDocs()).rejects.toThrow('500');
    expect(get(signedOutOf)).toBe(kind);

    answer(200, []);
    await getWorkspaceDocs();
    expect(get(signedOutOf)).toBeNull();
  });

  it('is noted when a WebSocket is refused, and cleared when one opens', async () => {
    vi.useFakeTimers();
    const sockets: { onopen?: () => void; onclose?: () => void; close(): void }[] = [];
    vi.stubGlobal('WebSocket', class {
      constructor() { sockets.push(this as never); }
      close() {}
    });
    answer(401, { kind: 'daemon' });
    const stop = connectWS(() => {});
    sockets[0].onclose!();
    await vi.advanceTimersByTimeAsync(1000);
    expect(get(signedOutOf)).toBe('daemon');

    sockets[1].onopen!();
    expect(get(signedOutOf)).toBeNull();
    stop();
    vi.useRealTimers();
  });
});

describe('postDocEdits', () => {
  const edit = { anchor: { rev: 'r1', start: 3, end: 4, exact: ' ', prefix: '- [', suffix: '] a' }, replacement: 'x' };
  function mockFetch(status: number, body: unknown) {
    const fetchMock = vi.fn(async (_url: string, _init?: RequestInit) => new Response(JSON.stringify(body), { status }));
    vi.stubGlobal('fetch', fetchMock);
    return fetchMock;
  }

  it('posts the edits so that they outlive the page', async () => {
    const fetchMock = mockFetch(200, { rev_id: 'r2', content: '- [x] a', rejected: [] });
    const result = await postDocEdits('r1', [edit], 'Check "a"', { name: 'Ann', email: 'a@x.org' }, 'Ab3xYz09QrSt');
    expect(result.rev_id).toBe('r2');
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe('/d/Ab3xYz09QrSt/api/doc/edits');
    expect(init!.keepalive).toBe(true);
    expect(JSON.parse(init!.body as string)).toEqual({
      base_rev: 'r1', message: 'Check "a"', edits: [edit],
      author_name: 'Ann', author_email: 'a@x.org',
    });
  });

  it('does not ask for keepalive past the browser limit', async () => {
    const fetchMock = mockFetch(200, { rev_id: 'r2', content: '', rejected: [] });
    await postDocEdits('r1', [{ ...edit, replacement: '字'.repeat(21_000) }], 'm');
    expect(fetchMock.mock.calls[0][1]!.keepalive).toBe(false);
  });

  it('reports edits that could not be applied, even when that is all of them', async () => {
    const rejected = [{ index: 0, reason: 'not_found' }];
    mockFetch(409, { error: 'no edits could be applied', head: 'r3', content: 'new', rejected });
    expect(await postDocEdits('r1', [edit], 'm')).toEqual({ rev_id: null, content: 'new', rejected });
  });

  it('treats "no changes" as done', async () => {
    mockFetch(400, { error: 'no changes' });
    expect(await postDocEdits('r1', [edit], 'm')).toEqual({ rev_id: null, content: null, rejected: [] });
  });

  it('throws on other failures', async () => {
    mockFetch(409, { error: 'concurrent edit conflict, please retry' });
    await expect(postDocEdits('r1', [edit], 'm')).rejects.toThrow(HttpError);
    mockFetch(413, { error: 'full', code: 'DOCUMENT_FULL' });
    await expect(postDocEdits('r1', [edit], 'm')).rejects.toThrow(DocumentFullError);
  });
});
