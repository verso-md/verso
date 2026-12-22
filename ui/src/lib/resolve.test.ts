import { beforeEach, describe, expect, it, vi } from 'vitest';
import { get } from 'svelte/store';
import { resolveFailureMessage, resolveThread } from './resolve';
import { DocumentFullError, HttpError, resolveComment } from './api';
import { comments, currentDocId } from './stores';
import type { Comment } from './types';

vi.mock('./api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./api')>()),
  resolveComment: vi.fn(),
}));

function comment(over: Partial<Comment> = {}): Comment {
  return {
    id: 'c1', thread_id: 'c1', parent_comment_id: null, contributor: 'x', body: 'hi',
    created_at: '2026-01-01T00:00:00Z', last_modified: '2026-01-01T00:00:00Z', anchor: null, status: 'active',
    ...over,
  };
}

describe('resolveThread', () => {
  beforeEach(() => vi.mocked(resolveComment).mockReset());

  it('leaves another document\'s threads alone after navigating', async () => {
    currentDocId.set('a');
    const root = comment();
    comments.set([root]);
    let finish!: (c: Comment) => void;
    vi.mocked(resolveComment).mockReturnValueOnce(new Promise(r => { finish = r; }));
    const done = resolveThread(root);
    expect(vi.mocked(resolveComment).mock.calls[0][2]).toBe('a');
    // Navigate to b, whose copy has the same comment ID.
    currentDocId.set('b');
    const bCopy = comment();
    comments.set([bCopy]);
    finish(comment({ status: 'resolved', last_modified: '2026-01-02T00:00:00Z' }));
    await done;
    expect(get(comments)).toEqual([bCopy]);

    // A failure doesn't roll back b's thread either.
    currentDocId.set('a');
    comments.set([root]);
    let fail!: (e: Error) => void;
    vi.mocked(resolveComment).mockReturnValueOnce(new Promise((_, rej) => { fail = rej; }));
    const failed = resolveThread(root);
    currentDocId.set('b');
    const bResolved = comment({ status: 'resolved' });
    comments.set([bResolved]);
    fail(new Error('boom'));
    await expect(failed).rejects.toThrow('boom');
    expect(get(comments)).toEqual([bResolved]);
    currentDocId.set(null);
  });

  it('stores the server copy on success', async () => {
    const root = comment();
    comments.set([root]);
    const server = comment({ status: 'resolved', last_modified: '2026-01-02T00:00:00Z' });
    vi.mocked(resolveComment).mockResolvedValueOnce(server);
    await resolveThread(root);
    expect(get(comments)).toEqual([server]);
  });

  it('marks the root resolved before the request finishes', async () => {
    const root = comment();
    comments.set([root]);
    let finish!: (c: Comment) => void;
    vi.mocked(resolveComment).mockReturnValueOnce(new Promise(r => { finish = r; }));
    const done = resolveThread(root);
    expect(get(comments)[0].status).toBe('resolved');
    finish(comment({ status: 'resolved' }));
    await done;
  });

  it('rolls back and rethrows on failure', async () => {
    const root = comment();
    comments.set([root]);
    vi.mocked(resolveComment).mockRejectedValueOnce(new Error('boom'));
    await expect(resolveThread(root)).rejects.toThrow('boom');
    expect(get(comments)[0].status).toBe('active');
  });

  it('keeps a newer live update instead of rolling back', async () => {
    const root = comment();
    comments.set([root]);
    let fail!: (e: Error) => void;
    vi.mocked(resolveComment).mockReturnValueOnce(new Promise((_, rej) => { fail = rej; }));
    const done = resolveThread(root);
    const live = comment({ status: 'resolved', last_modified: '2026-01-03T00:00:00Z' });
    comments.set([live]);
    fail(new Error('boom'));
    await expect(done).rejects.toThrow('boom');
    expect(get(comments)).toEqual([live]);
  });
});

describe('resolveFailureMessage', () => {
  const full = new DocumentFullError('Document is full: run `verso pack`.');

  it('counts failures when none is a full document', () => {
    expect(resolveFailureMessage([new HttpError(500, 'x')], 1)).toBe('Failed to resolve.');
    expect(resolveFailureMessage([new HttpError(500, 'x')], 2)).toBe('Failed to resolve 1 of 2.');
  });

  it("shows the server's message when every resolve hit the cap", () => {
    expect(resolveFailureMessage([full, full], 2)).toBe(full.message);
  });

  it("keeps the server's message when only some resolves failed", () => {
    expect(resolveFailureMessage([new HttpError(500, 'x'), full], 3))
      .toBe(`Failed to resolve 2 of 3. ${full.message}`);
  });
});
