import { afterEach, describe, expect, it, vi } from 'vitest';
import { DocumentFullError, HttpError, acceptSuggestion, rejectSuggestion } from './api';
import type { Suggestion } from './types';
import { detachedAnchor, detachedStateFromError, keepHeldRows, watchLeave, patchIfUnreplaced, refusalPatch, resolvedStatusFromError, suggestionActionErrorMessage, undoErrorMessage } from './suggestionState';

afterEach(() => {
  vi.unstubAllGlobals();
});

describe('detachedAnchor', () => {
  it('is null for an attached or never re-anchored suggestion', () => {
    expect(detachedAnchor({ anchor_state: 'attached' })).toBeNull();
    expect(detachedAnchor({})).toBeNull();
  });

  it('explains stale and orphaned suggestions', () => {
    expect(detachedAnchor({ anchor_state: 'stale' })).toBe("This suggestion's text, or the text around it, changed since it was written; reject it or re-suggest.");
    expect(detachedAnchor({ anchor_state: 'orphaned' })).toBe('The text this suggestion replaces is no longer in the document; reject it or re-suggest.');
  });
});

describe('suggestionActionErrorMessage', () => {
  /** The error `acceptSuggestion` throws for a refusal with this status and body. */
  async function refusal(status: number, error: string): Promise<unknown> {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({ error }), { status })));
    return acceptSuggestion('s1').catch((e: unknown) => e);
  }

  it.each([
    ['suggestion is stale: the text it replaces, or the text around it, has changed since it was made', "This suggestion's text, or the text around it, changed since it was written; reject it or re-suggest."],
    ['suggestion is orphaned: the text it replaces can no longer be located', 'The text this suggestion replaces is no longer in the document; reject it or re-suggest.'],
    ['suggestion was already accepted', 'This suggestion was already accepted.'],
    ['suggestion was already rejected', 'This suggestion was already rejected.'],
    ['suggestion no longer applies: an overlapping suggestion was accepted', 'An overlapping suggestion was accepted, so this one no longer applies.'],
    ['suggestion has an empty anchor: it marks no text to replace', "This suggestion marks no text, so it can't be accepted; reject it."],
  ])('maps the 409 reason %j', async (reason, message) => {
    const err = await refusal(409, reason);
    expect(err).toBeInstanceOf(HttpError);
    expect((err as HttpError).reason).toBe(reason);
    expect(suggestionActionErrorMessage(err, 'Failed to accept.')).toBe(message);
  });

  it('shows an unrecognised 4xx reason as a sentence', async () => {
    const err = await refusal(404, 'suggestion not found');
    expect(suggestionActionErrorMessage(err, 'Failed to accept.')).toBe('Suggestion not found.');
  });

  it('carries the reason from a refused reject', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({ error: 'suggestion already accepted' }), { status: 409 })));
    const err = await rejectSuggestion('s1').catch((e: unknown) => e);
    expect(suggestionActionErrorMessage(err, 'Failed to reject.')).toBe('This suggestion was already accepted.');
  });

  it('falls back for a server error or a body without a reason', async () => {
    expect(suggestionActionErrorMessage(await refusal(500, 'disk on fire'), 'Failed to accept.')).toBe('Failed to accept.');
    vi.stubGlobal('fetch', vi.fn(async () => new Response('not json', { status: 409 })));
    const err = await acceptSuggestion('s1').catch((e: unknown) => e);
    expect(suggestionActionErrorMessage(err, 'Failed to accept.')).toBe('Failed to accept.');
    expect(suggestionActionErrorMessage(new Error('network'), 'Failed to accept.')).toBe('Failed to accept.');
  });

  it('keeps the document-full message', () => {
    expect(suggestionActionErrorMessage(new DocumentFullError('Document is full.'), 'Failed.')).toBe('Document is full.');
  });
});

describe('resolvedStatusFromError and undoErrorMessage', () => {
  const err = (status: number, reason: string | null) => new HttpError(status, 'x', reason);

  it('reads the status a 409 names', () => {
    expect(resolvedStatusFromError(err(409, 'suggestion was already accepted'))).toBe('accepted');
    expect(resolvedStatusFromError(err(409, 'suggestion already accepted'))).toBe('accepted');
    expect(resolvedStatusFromError(err(409, 'suggestion was already rejected'))).toBe('rejected');
    expect(resolvedStatusFromError(err(409, 'suggestion no longer applies: an overlapping suggestion was accepted'))).toBe('not_applicable');
    expect(resolvedStatusFromError(err(409, 'suggestion is stale: ...'))).toBeNull();
    expect(resolvedStatusFromError(err(500, 'suggestion was already accepted'))).toBeNull();
    expect(resolvedStatusFromError(new Error('x'))).toBeNull();
  });

  it('reads the anchor state a 409 names', () => {
    expect(detachedStateFromError(err(409, 'suggestion is stale: the text it replaces, or the text around it, has changed since it was made'))).toBe('stale');
    expect(detachedStateFromError(err(409, 'suggestion is orphaned: the text it replaces can no longer be located'))).toBe('orphaned');
    expect(detachedStateFromError(err(409, 'suggestion was already accepted'))).toBeNull();
    expect(detachedStateFromError(err(500, 'suggestion is stale: x'))).toBeNull();
  });

  it('explains a refused undo', () => {
    expect(undoErrorMessage(err(403, 'only its author can accept a suggestion that was rejected'))).toBe('Only its author can accept a suggestion that was rejected.');
    expect(undoErrorMessage(err(403, null))).toBe('Not permitted.');
    expect(undoErrorMessage(err(409, 'the text the suggestion replaces is no longer in the document; make a new suggestion instead'))).toBe('The text the suggestion replaces is no longer in the document; make a new suggestion instead.');
    expect(undoErrorMessage(err(409, 'working copy has uncommitted changes; commit or undo them first'))).toBe('Working copy has uncommitted changes; commit or undo them first.');
    expect(undoErrorMessage(err(409, 'suggestion is stale: x'))).toBe("This suggestion's text, or the text around it, changed since it was written; reject it or re-suggest.");
    expect(undoErrorMessage(new Error('network'))).toBe('Failed to undo.');
  });

  it('maps the hosted reject 404 and CAS exhaustion', () => {
    expect(suggestionActionErrorMessage(err(404, 'suggestion not found or not pending'), 'F')).toBe('This suggestion is no longer pending.');
    expect(suggestionActionErrorMessage(err(409, 'concurrent writers (CAS exhausted)'), 'F')).toBe('Someone else changed this document at the same time; try again.');
  });
});

describe('refusalPatch and patchIfUnreplaced', () => {
  const err = (reason: string) => new HttpError(409, 'x', reason);
  const record = (over: Partial<Suggestion> = {}): Suggestion => ({
    id: 's1', contributor: 'c', created_at: 't', last_modified: 't',
    anchor: { rev: 'r', start: 0, end: 1, exact: 'a', prefix: '', suffix: '' },
    replacement: 'b', status: 'pending', anchor_state: 'attached',
    applied_at: null, applied_in_rev: null, ...over,
  });

  it('reads the status or anchor state a refusal names', () => {
    expect(refusalPatch(err('suggestion was already accepted'))).toEqual({ status: 'accepted' });
    expect(refusalPatch(err('suggestion is stale: x'))).toEqual({ anchor_state: 'stale' });
    expect(refusalPatch(new Error('network'))).toEqual({});
  });

  it('patches the record while it is still the one the request saw', () => {
    const r = record({ status: 'accepted' });
    const other = record({ id: 's2' });
    const out = patchIfUnreplaced([other, r], r, { status: 'pending', ...refusalPatch(err('suggestion is stale: x')) });
    expect(out[0]).toBe(other);
    expect(out[1]).toMatchObject({ status: 'pending', anchor_state: 'stale' });
  });

  // Re-anchoring changes anchor_state without bumping last_modified, so a
  // refetch that arrives before a delayed stale 409 has the same timestamp.
  it('leaves a record a refetch replaced while the request was in flight', () => {
    const atRequest = record();
    const refetched = record({ anchor_state: 'attached' });
    const all = [refetched];
    expect(patchIfUnreplaced(all, atRequest, refusalPatch(err('suggestion is stale: x')))).toBe(all);
    expect(all[0].anchor_state).toBe('attached');
  });

  it('is a no-op for an empty patch or a missing record', () => {
    const r = record();
    const all = [r];
    expect(patchIfUnreplaced(all, r, {})).toBe(all);
    expect(patchIfUnreplaced(all, undefined, { status: 'accepted' })).toBe(all);
  });
});

describe('keepHeldRows', () => {
  const rows = (...ids: string[]) => ids.map(id => ({ id }));
  const ids = (r: { id: string }[]) => r.map(x => x.id);

  it('returns the rows unchanged when none is held', () => {
    const r = rows('a', 'b');
    expect(keepHeldRows(r, {})).toBe(r);
  });

  it('keeps a held row below the row that was above it', () => {
    // `b` re-sorted to the bottom after a refusal resolved it.
    expect(ids(keepHeldRows(rows('a', 'c', 'd', 'b'), { b: 'a' }))).toEqual(['a', 'b', 'c', 'd']);
    expect(ids(keepHeldRows(rows('c', 'a', 'b'), { a: null }))).toEqual(['a', 'c', 'b']);
  });

  it('keeps a chain of held rows in order', () => {
    expect(ids(keepHeldRows(rows('c', 'b', 'a', 'd'), { c: 'b', b: 'a' }))).toEqual(['a', 'b', 'c', 'd']);
  });

  it('keeps rows held below the same row in order', () => {
    expect(ids(keepHeldRows(rows('c', 'a', 'b'), { a: null, b: null }))).toEqual(['a', 'b', 'c']);
    expect(ids(keepHeldRows(rows('a', 'd', 'b', 'c'), { b: 'a', c: 'a' }))).toEqual(['a', 'b', 'c', 'd']);
  });

  it('keeps a chain below a held row whose row above is gone', () => {
    // `b` falls back to its sorted place; `c` still follows `b`.
    expect(ids(keepHeldRows(rows('c', 'b', 'a'), { c: 'b', b: 'gone' }))).toEqual(['b', 'c', 'a']);
    expect(ids(keepHeldRows(rows('a', 'd', 'b', 'c'), { c: 'b', b: 'gone' }))).toEqual(['a', 'd', 'b', 'c']);
  });

  it("doesn't split another held group when the row above one is gone", () => {
    // `c` (row above gone) stays in its sorted place; `b` stays right below `a`.
    expect(ids(keepHeldRows(rows('b', 'c', 'a', 'd'), { b: 'a', c: 'gone' }))).toEqual(['c', 'a', 'b', 'd']);
    expect(ids(keepHeldRows(rows('a', 'c', 'b', 'd'), { b: 'a', c: 'gone' }))).toEqual(['a', 'b', 'c', 'd']);
  });

  it("doesn't split a held group when releasing a cycle", () => {
    // `x`/`y` wait on each other; `b` stays right below `a`.
    expect(ids(keepHeldRows(rows('b', 'x', 'y', 'a'), { b: 'a', x: 'y', y: 'x' }))).toEqual(['a', 'b', 'x', 'y']);
  });

  it('releases a cycle to sorted order', () => {
    expect(ids(keepHeldRows(rows('a', 'b', 'c'), { a: 'b', b: 'a' }))).toEqual(['a', 'b', 'c']);
  });

  it('falls back to the sorted place when the row above is gone', () => {
    expect(ids(keepHeldRows(rows('a', 'b', 'c'), { b: 'gone' }))).toEqual(['a', 'b', 'c']);
  });
});

describe('watchLeave', () => {
  it('notes a press or focus outside the scope, and nothing after stop', () => {
    document.body.innerHTML = '<div id="row"><button id="in">in</button></div><p id="out">text</p><button id="other">x</button>';
    const row = () => document.getElementById('row');
    const press = (id: string) => document.getElementById(id)!.dispatchEvent(new Event('pointerdown', { bubbles: true }));

    const inside = watchLeave(row);
    press('in');
    document.getElementById('in')!.focus();
    expect(inside.left()).toBe(false);
    press('out');
    expect(inside.left()).toBe(true);
    inside.stop();

    const focusOut = watchLeave(row);
    document.getElementById('other')!.focus();
    expect(focusOut.left()).toBe(true);
    focusOut.stop();

    const stopped = watchLeave(row);
    stopped.stop();
    press('out');
    expect(stopped.left()).toBe(false);
  });
});
