import { afterEach, describe, expect, it, vi } from 'vitest';
import { DraftStamp, TimeoutError, describeSubmitError, nowCreatedAt, submitDraft, submitFailureText } from './draftSubmit';
import { DocumentFullError, HttpError, RateLimitedError, StaleRevisionError, UncommittedCopyError, postSuggestion } from './api';
import type { Anchor } from './types';

const anchor: Anchor = { rev: 'r', start: 0, end: 5, exact: 'Hello', prefix: '', suffix: '' };

function sequentialClock() {
  let n = 0;
  return () => new Date(Date.UTC(2026, 0, 1, 0, 0, 0, n++)).toISOString();
}

/** Capture the JSON body of every fetch; fail the first `failures` calls. */
function mockFetch(failures: number) {
  const bodies: Record<string, unknown>[] = [];
  let calls = 0;
  vi.stubGlobal('fetch', vi.fn(async (_url: string, init: RequestInit) => {
    bodies.push(JSON.parse(init.body as string));
    if (calls++ < failures) return new Response('{}', { status: 500 });
    return new Response(JSON.stringify({ id: 's1' }), { status: 201 });
  }));
  return bodies;
}

afterEach(() => {
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe('nowCreatedAt', () => {
  it('uses the server format (millisecond precision, Z suffix)', () => {
    expect(nowCreatedAt()).toMatch(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$/);
  });
});

describe('submitDraft', () => {
  it('resends the same created_at after a failed POST', async () => {
    const bodies = mockFetch(1);
    const stamp = new DraftStamp(sequentialClock());
    const send = (opts: { createdAt: string; signal: AbortSignal }) =>
      postSuggestion('Howdy', anchor, undefined, opts);

    await expect(submitDraft(stamp, 'Howdy', send)).rejects.toThrow();
    await submitDraft(stamp, 'Howdy', send);

    expect(bodies).toHaveLength(2);
    expect(bodies[0].created_at).toBeTypeOf('string');
    expect(bodies[1].created_at).toBe(bodies[0].created_at);
  });

  it('sends a different created_at for a new draft after success', async () => {
    const bodies = mockFetch(0);
    const stamp = new DraftStamp(sequentialClock());
    const send = (opts: { createdAt: string; signal: AbortSignal }) =>
      postSuggestion('Howdy', anchor, undefined, opts);

    await submitDraft(stamp, 'Howdy', send);
    await submitDraft(stamp, 'Howdy', send);

    expect(bodies[1].created_at).not.toBe(bodies[0].created_at);
  });

  it('aborts and throws TimeoutError when the request hangs', async () => {
    vi.useFakeTimers();
    const stamp = new DraftStamp(sequentialClock());
    let seen: AbortSignal | undefined;
    const p = submitDraft(stamp, 'Howdy', ({ signal }) => {
      seen = signal;
      return new Promise((_, reject) => {
        signal.addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')));
      });
    }, 15_000);
    const assertion = expect(p).rejects.toBeInstanceOf(TimeoutError);
    await vi.advanceTimersByTimeAsync(15_000);
    await assertion;
    expect(seen?.aborted).toBe(true);
    // Draft keeps the stamp minted for the first attempt.
    expect(stamp.get('Howdy')).toBe('2026-01-01T00:00:00.000Z');
  });

  it('mints a new created_at when the draft text is edited after a failure', async () => {
    const bodies = mockFetch(1);
    const stamp = new DraftStamp(sequentialClock());
    const send = (text: string) => (opts: { createdAt: string; signal: AbortSignal }) =>
      postSuggestion(text, anchor, undefined, opts);

    await expect(submitDraft(stamp, 'Howdy', send('Howdy'))).rejects.toThrow();
    expect(stamp.isStale('Howdy!')).toBe(true);
    await submitDraft(stamp, 'Howdy!', send('Howdy!'));

    expect(bodies[1].created_at).not.toBe(bodies[0].created_at);
  });
});

describe('describeSubmitError', () => {
  it('does not offer retry for a stale revision', () => {
    const info = describeSubmitError(new StaleRevisionError('r2'));
    expect(info.retryable).toBe(false);
    expect(info.message).toMatch(/select the text again/);
  });

  it('offers retry for timeouts, network errors, 5xx and 409', () => {
    expect(describeSubmitError(new TimeoutError(15_000)).retryable).toBe(true);
    expect(describeSubmitError(new TypeError('Failed to fetch')).retryable).toBe(true);
    expect(describeSubmitError(new HttpError(500, 'x')).retryable).toBe(true);
    expect(describeSubmitError(new HttpError(409, 'x')).retryable).toBe(true);
  });

  it('does not offer retry for other 4xx responses', () => {
    const info = describeSubmitError(new HttpError(400, 'x'));
    expect(info.retryable).toBe(false);
    expect(info.message).toContain('400');
  });

  it("shows the server's message for a full document, without retry", () => {
    const info = describeSubmitError(new DocumentFullError('Document is full: run `verso pack`'));
    expect(info).toEqual({ message: 'Document is full: run `verso pack`', retryable: false });
  });

  it("shows the server's message for an uncommitted copy, with retry", async () => {
    const error = 'This text has an uncommitted copy. Commit first, then suggest again.';
    vi.stubGlobal('fetch', vi.fn(async () =>
      new Response(JSON.stringify({ error, code: 'UNCOMMITTED_COPY' }), { status: 409 })));
    const e = await postSuggestion('Howdy', anchor).catch(e => e);
    expect(e).toBeInstanceOf(UncommittedCopyError);
    expect(describeSubmitError(e)).toEqual({ message: error, retryable: true });
  });

  it("shows the server's message for a rate limit, with retry", () => {
    const msg = 'rate limited: too many writes from your address; try again in 30 seconds';
    expect(describeSubmitError(new RateLimitedError(msg))).toEqual({ message: msg, retryable: true });
  });
});

describe('submitFailureText', () => {
  it("puts a full document's server message after what failed", () => {
    const e = new DocumentFullError('Document is full: run `verso pack`.');
    expect(submitFailureText('reply', e)).toBe("Couldn't post reply. Document is full: run `verso pack`.");
  });

  it('describes other failures generically', () => {
    expect(submitFailureText('reply', new TypeError('Failed to fetch')))
      .toBe("Couldn't post reply. Could not reach the server.");
  });
});
