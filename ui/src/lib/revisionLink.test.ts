import { afterEach, describe, expect, it, vi } from 'vitest';
import { fetchLinkedRevision, RevisionLinkError } from './revisionLink';
import type { Revision } from './types';

const A = 'abcdef12'.padEnd(64, '0');
const B = 'abcdef12'.padEnd(64, '1');
const C = '99999999'.padEnd(64, '9');

const list = (...ids: string[]) => Promise.resolve(ids.map(rev_id => ({ rev_id }) as Revision));

/** Answer revision requests: an ID gives that revision, a number that status. */
function serve(answers: Record<string, string | [number, string?]>) {
  const fetchMock = vi.fn(async (url: string) => {
    const answer = answers[url.split('/').pop()!] ?? [404, 'revision not found'];
    return typeof answer === 'string'
      ? new Response(JSON.stringify({ rev_id: answer, content: 'text' }))
      : new Response(JSON.stringify({ error: answer[1] }), { status: answer[0] });
  });
  vi.stubGlobal('fetch', fetchMock);
  return fetchMock;
}

async function problem(asked: string[], ids: string[] = [A]): Promise<unknown> {
  const e = await fetchLinkedRevision(asked, null, list(...ids)).then(() => null, e => e);
  return e instanceof RevisionLinkError ? e.problem : e;
}

afterEach(() => vi.unstubAllGlobals());

describe('fetchLinkedRevision', () => {
  it('takes a full ID, also one outside the list', async () => {
    serve({ [C]: C });
    expect((await fetchLinkedRevision([C], null, list(A))).rev_id).toBe(C);
  });

  it('takes a prefix of 8 characters', async () => {
    serve({ abcdef12: A });
    expect((await fetchLinkedRevision(['abcdef12'], null, list(A, C))).rev_id).toBe(A);
  });

  it('asks for the full ID if the server takes no prefix', async () => {
    for (const status of [400, 404]) {
      serve({ abcdef12: [status], [A]: A });
      expect((await fetchLinkedRevision(['abcdef12'], null, list(A, C))).rev_id).toBe(A);
    }
  });

  it('refuses what is not one revision ID, without asking the server', async () => {
    const asked = serve({});
    for (const id of ['', 'abcdef1', 'ABCDEF12', 'abcdefg1', `${A}0`, '../../doc', ' abcdef12']) {
      expect(await problem([id]), id).toBe('invalid');
    }
    expect(await problem([A, A])).toBe('several');
    expect(asked).not.toHaveBeenCalled();
  });

  it('says when a prefix is ambiguous, in the list or by the server', async () => {
    serve({ abcdef12: [400, 'ambiguous revision prefix: abcdef12 (2 matches)'], [A]: A });
    expect(await problem(['abcdef12'], [A, B])).toBe('ambiguous');
    expect(await problem(['abcdef12'], [A])).toBe('ambiguous');
  });

  it('says what the server did', async () => {
    serve({});
    expect(await problem([A])).toBe('unknown');
    serve({ [A]: [403, 'Ask the owner.'] });
    await expect(fetchLinkedRevision([A], null, list(A))).rejects.toMatchObject({ problem: 'refused', reason: 'Ask the owner.' });
    serve({ [A]: [500, 'disk error'] });
    await expect(fetchLinkedRevision([A], null, list(A))).rejects.toMatchObject({ problem: 'failed', reason: 'disk error' });
  });

  it('does not call a valid prefix invalid when the server refuses it and the list has no match', async () => {
    serve({ abcdef12: [400, 'full revision ID required'] });
    await expect(fetchLinkedRevision(['abcdef12'], null, list(C))).rejects
      .toMatchObject({ problem: 'failed', reason: 'full revision ID required' });
  });

  it('does not take another revision for the one asked for', async () => {
    serve({ [A]: C });
    expect(await problem([A])).toBe('failed');
  });

  it('says when the connection was lost or the reply is not JSON', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('Failed to fetch'); }));
    await expect(fetchLinkedRevision([A], null, list(A))).rejects.toMatchObject({ problem: 'failed', reason: 'The connection was lost.' });
    vi.stubGlobal('fetch', vi.fn(async () => new Response('<html>')));
    await expect(fetchLinkedRevision([A], null, list(A))).rejects.toMatchObject({ problem: 'failed', reason: "Its reply can't be read." });
  });

  it('leaves an ended session to the page', async () => {
    serve({ [A]: [401] });
    expect(await problem([A])).toMatchObject({ status: 401 });
  });
});
