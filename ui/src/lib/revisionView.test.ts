import { afterEach, describe, expect, it, vi } from 'vitest';
import { get } from 'svelte/store';
import { applyLatest, cancelRevisionRequest, clearRevisionSelection, fixedRevisionView, imageParameter, latestDocument, showLinkedRevision, shownRevision, showsLinkedRevision, viewRevision } from './revisionView';
import { currentDocId, doc, imageRevision, selectedRevision } from './stores';
import type { Doc, Revision } from './types';

vi.mock('./api', () => ({
  getRevision: vi.fn(),
}));
import { getRevision } from './api';

function rev(id: string, message: string | null = null): Revision {
  return { rev_id: id, parents: [], contributor: 'c', message, created_at: '2026-08-21T12:00:00Z', content_hash: 'h' };
}

const revisions = [rev('head1', 'latest'), rev('old1', 'Initial draft')];

describe('fixedRevisionView', () => {
  it('is null when nothing is selected', () => {
    expect(fixedRevisionView(null, revisions)).toBeNull();
  });

  it('describes the selected revision, also if it is HEAD', () => {
    expect(fixedRevisionView('old1', revisions)).toEqual({ revId: 'old1', revision: revisions[1] });
    expect(fixedRevisionView('head1', revisions)).toEqual({ revId: 'head1', revision: revisions[0] });
  });

  it('still reports a revision missing from the list', () => {
    expect(fixedRevisionView('gone', revisions)).toEqual({ revId: 'gone', revision: null });
  });
});

describe('viewRevision', () => {
  const baseDoc = { content: 'live content', head: 'head1' } as Doc;

  function deferred() {
    let resolve: (v: unknown) => void = () => {};
    const promise = new Promise(r => { resolve = r as (v: unknown) => void; });
    return { promise, resolve };
  }

  /** Load the live doc, then show `old1` the way the sidebar does. */
  async function showOld() {
    doc.set(baseDoc);
    vi.mocked(getRevision).mockResolvedValueOnce({ ...rev('old1'), content: 'old content' });
    expect(await viewRevision('old1')).toBe(true);
  }

  afterEach(() => {
    vi.mocked(getRevision).mockReset();
    selectedRevision.set(null);
    currentDocId.set(null);
    doc.set(null);
  });

  it('back to latest restores the live working copy without fetching', async () => {
    await showOld();
    vi.mocked(getRevision).mockClear();
    await viewRevision(null);
    expect(getRevision).not.toHaveBeenCalled();
    expect(get(selectedRevision)).toBeNull();
    expect(get(doc)?.content).toBe('live content');
  });

  it('back to latest includes live updates received while viewing old', async () => {
    await showOld();
    // WS handler's old-revision branch: same HEAD, new working-copy text.
    applyLatest('edited outside', 'head1');
    expect(get(doc)?.content).toBe('old content');
    await viewRevision(null);
    expect(get(doc)?.content).toBe('edited outside');
    // Push: HEAD moved too.
    await showOld();
    applyLatest('pushed content', 'head2');
    expect(get(doc)).toMatchObject({ content: 'old content', head: 'head2' });
    await viewRevision(null);
    expect(get(doc)).toMatchObject({ content: 'pushed content', head: 'head2' });
  });

  it('asks for the revision’s own images only if the server has them, and for the latest anew after that', async () => {
    // What a view that renders `doc` finds at each change of it.
    const seen: string[][] = [];
    const stop = doc.subscribe(d => { if (d) seen.push([d.content, imageParameter()]); });
    doc.set(baseDoc);
    vi.mocked(getRevision).mockResolvedValueOnce({ ...rev('old1'), content: 'live content', assets_by_rev: true });
    await viewRevision('old1');
    await viewRevision(null);
    applyLatest('edited', 'head1');
    showLinkedRevision(baseDoc, { ...rev('head1'), content: 'committed', assets_by_rev: true }, null, 'head1');
    // Another server answers now, one that doesn't know `rev` there.
    vi.mocked(getRevision).mockResolvedValueOnce({ ...rev('old1'), content: 'old content' });
    await viewRevision('old1');
    stop();
    const [before, back] = [seen[0][1], seen[2][1]];
    expect(back).toMatch(/^reload=\d+$/);
    expect(back).not.toBe(before);
    expect(seen).toEqual([
      ['live content', before], ['live content', 'rev=old1'], ['live content', back],
      ['edited', back], ['committed', 'rev=head1'], ['old content', back],
    ]);
    showLinkedRevision(baseDoc, { ...rev('old1'), content: 'x', assets_by_rev: true }, null, 'old1');
    clearRevisionSelection();
    expect(get(imageRevision)).toBeNull();
  });

  it('keeps the current view until the revision has loaded', async () => {
    doc.set(baseDoc);
    const old = deferred();
    vi.mocked(getRevision).mockImplementationOnce(() => old.promise as never);
    const pending = viewRevision('old1');
    expect(get(selectedRevision)).toBeNull();
    expect(get(doc)?.content).toBe('live content');
    old.resolve({ ...rev('old1'), content: 'old content' });
    await pending;
    expect(get(selectedRevision)).toBe('old1');
    expect(get(doc)?.content).toBe('old content');
  });

  it('leaves the current view in place when loading fails', async () => {
    doc.set(baseDoc);
    vi.mocked(getRevision).mockRejectedValueOnce(new Error('network'));
    await expect(viewRevision('old1')).rejects.toThrow('network');
    expect(get(selectedRevision)).toBeNull();
    expect(get(doc)?.content).toBe('live content');
  });

  it('back to latest cancels a pending history click', async () => {
    doc.set(baseDoc);
    const old = deferred();
    vi.mocked(getRevision).mockImplementationOnce(() => old.promise as never);
    const first = viewRevision('old1');
    expect(await viewRevision(null)).toBe(true);
    old.resolve({ ...rev('old1'), content: 'old content' });
    // Superseded: says so, so the caller doesn't act on it.
    expect(await first).toBe(false);
    expect(get(selectedRevision)).toBeNull();
    expect(get(doc)?.content).toBe('live content');
  });

  it('clearRevisionSelection discards an in-flight fetch', async () => {
    doc.set(baseDoc);
    const old = deferred();
    vi.mocked(getRevision).mockImplementationOnce(() => old.promise as never);
    const pending = viewRevision('old1');
    clearRevisionSelection();
    old.resolve({ ...rev('old1'), content: 'old content' });
    await pending;
    expect(get(selectedRevision)).toBeNull();
    expect(get(doc)?.content).toBe('live content');
  });

  it('a live update during a history click does not cancel it', async () => {
    doc.set(baseDoc);
    const old = deferred();
    vi.mocked(getRevision).mockImplementationOnce(() => old.promise as never);
    const pending = viewRevision('old1');
    // WS handler's apply branch while nothing is selected yet.
    doc.update(d => (d ? { ...d, content: 'newer live' } : d));
    old.resolve({ ...rev('old1'), content: 'old content' });
    await pending;
    expect(get(selectedRevision)).toBe('old1');
    expect(get(doc)?.content).toBe('old content');
    // And back to latest returns the newer live text, not the pre-click one.
    await viewRevision(null);
    expect(get(doc)?.content).toBe('newer live');
  });

  it('fetches from the current workspace document', async () => {
    doc.set(baseDoc);
    currentDocId.set('designs/spec');
    vi.mocked(getRevision).mockResolvedValueOnce({ ...rev('old1'), content: 'old content' });
    await viewRevision('old1');
    expect(getRevision).toHaveBeenCalledWith('old1', 'designs/spec');
    expect(get(doc)?.content).toBe('old content');
  });

  it('drops a response that lands after the reader opened another document', async () => {
    doc.set(baseDoc);
    currentDocId.set('designs/spec');
    const old = deferred();
    vi.mocked(getRevision).mockImplementationOnce(() => old.promise as never);
    const pending = viewRevision('old1');
    currentDocId.set('notes/notes');
    old.resolve({ ...rev('old1'), content: 'old content' });
    await pending;
    expect(get(selectedRevision)).toBeNull();
    expect(get(doc)?.content).toBe('live content');
  });

  it('treats selecting HEAD as no selection', async () => {
    await showOld();
    await viewRevision('head1');
    expect(get(selectedRevision)).toBeNull();
    expect(get(doc)?.content).toBe('live content');
  });
});

describe('a linked revision', () => {
  const live = { content: 'uncommitted', head: 'head1' } as Doc;
  const linked = { ...rev('head1'), content: 'committed' };

  afterEach(() => {
    vi.mocked(getRevision).mockReset();
    clearRevisionSelection();
    doc.set(null);
    window.history.replaceState(null, '', '/');
  });

  function open() {
    window.history.replaceState(null, '', '/d/abc?rev=head1#intro');
    showLinkedRevision(live, linked, null, 'head1');
  }

  it('is shown as committed, also if it is HEAD, and stays when the text changes', async () => {
    open();
    expect(get(selectedRevision)).toBe('head1');
    expect(get(doc)?.content).toBe('committed');
    expect(latestDocument()).toEqual(live);
    applyLatest('newer', 'head2');
    expect(get(doc)).toMatchObject({ content: 'committed', head: 'head2' });
    expect(window.location.search).toBe('?rev=head1');
  });

  it('back to latest shows the newest text and takes rev out of the address', async () => {
    open();
    applyLatest('newer', 'head2');
    const entries = window.history.length;
    await viewRevision(null);
    expect(get(doc)).toMatchObject({ content: 'newer', head: 'head2' });
    expect(window.location.pathname + window.location.search + window.location.hash).toBe('/d/abc#intro');
    // A new entry, so Back returns to the link.
    expect(window.history.length).toBe(entries + 1);
  });

  it('picking another revision takes rev out of the address, once it is shown', async () => {
    open();
    vi.mocked(getRevision).mockRejectedValueOnce(new Error('network'));
    await expect(viewRevision('old1')).rejects.toThrow();
    expect(window.location.search).toBe('?rev=head1');
    expect(showsLinkedRevision(null, ['head1'])).toBe(true);
    vi.mocked(getRevision).mockResolvedValueOnce({ ...rev('old1'), content: 'old content' });
    await viewRevision('old1');
    expect(window.location.search).toBe('');
    expect(showsLinkedRevision(null, ['head1'])).toBe(false);
  });

  it('is known by its document and by rev as asked for', () => {
    expect(showsLinkedRevision(null, ['head1'])).toBe(false);
    open();
    expect(showsLinkedRevision(null, ['head1'])).toBe(true);
    expect(showsLinkedRevision('other', ['head1'])).toBe(false);
    expect(showsLinkedRevision(null, ['old1'])).toBe(false);
    expect(showsLinkedRevision(null, ['head1', 'head1'])).toBe(false);
  });

  it('is not changed by a history click from before', async () => {
    doc.set(live);
    let resolve: (v: unknown) => void = () => {};
    vi.mocked(getRevision).mockImplementationOnce(() => new Promise(r => { resolve = r as typeof resolve; }) as never);
    const pending = viewRevision('old1');
    cancelRevisionRequest();
    open();
    resolve({ ...rev('old1'), content: 'old content' });
    expect(await pending).toBe(false);
    expect(get(doc)?.content).toBe('committed');
    expect(window.location.search).toBe('?rev=head1');
  });

  it('leaves the address alone while no document is loaded', async () => {
    window.history.replaceState(null, '', '/d/abc?rev=nope');
    expect(await viewRevision(null)).toBe(false);
    expect(window.location.search).toBe('?rev=nope');
  });
});

describe('exitCompare', () => {
  it('returns to the document view and drops the revision pair', async () => {
    const { diffRevisions, viewMode } = await import('./stores');
    const { exitCompare } = await import('./revisionView');
    viewMode.set('diff');
    diffRevisions.set(['a', 'b']);
    exitCompare();
    expect(get(viewMode)).toBe('doc');
    expect(get(diffRevisions)).toBeNull();
  });
});

describe('shownRevision', () => {
  it('is HEAD when nothing older is selected', () => {
    expect(shownRevision(null, 'h2')).toBe('h2');
    expect(shownRevision('h2', 'h2')).toBe('h2');
  });

  it('is the selected revision while an old one is on screen', () => {
    expect(shownRevision('h1', 'h2')).toBe('h1');
  });

  it('is null for a document with no HEAD', () => {
    expect(shownRevision(null, null)).toBeNull();
  });
});
