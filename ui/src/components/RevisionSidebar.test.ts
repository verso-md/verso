import { flushSync, mount, unmount } from 'svelte';
import { get } from 'svelte/store';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { getRevision } from '../lib/api';
import { clearRevisionSelection } from '../lib/revisionView';
import { diffRevisions, doc, revisions, selectedRevision, viewMode } from '../lib/stores';
import type { Doc, Revision } from '../lib/types';
import RevisionSidebar from './RevisionSidebar.svelte';

const server = vi.hoisted(() => ({ base: '' }));
vi.mock('../lib/api', async original => ({
  ...await original<typeof import('../lib/api')>(),
  get BASE() { return server.base; },
  getRevision: vi.fn(),
}));

const HEAD = 'a1'.repeat(32);
const OLD = 'b2'.repeat(32);
const rev = (rev_id: string, message: string) =>
  ({ rev_id, parents: [], contributor: 'c', message, created_at: '2026-08-21T12:00:00Z', content_hash: 'h' }) as Revision;
const link = (id: string) => `${window.location.origin}/d/abc/plan?rev=${id}`;

const writeText = vi.fn<(text: string) => Promise<void>>();
let sidebar: ReturnType<typeof mount> | null = null;

function show(base: string) {
  server.base = base;
  sidebar = mount(RevisionSidebar, { target: document.body });
  flushSync();
}

const copyButtons = () => [...document.querySelectorAll<HTMLButtonElement>('button[aria-label^="Copy link to this revision"]')];
const status = () => document.querySelector('[role=status].sr-only')!.textContent;
const shownLink = () => document.querySelector<HTMLInputElement>('input[aria-label="Link to this revision"]');

async function copy(row: number) {
  copyButtons()[row].click();
  await vi.advanceTimersByTimeAsync(0);
  flushSync();
}

beforeEach(() => {
  vi.useFakeTimers();
  writeText.mockReset().mockResolvedValue();
  vi.mocked(getRevision).mockReset().mockImplementation(async id => ({ ...rev(id, 'm'), content: 'old text' }));
  vi.stubGlobal('navigator', { clipboard: { writeText } });
  vi.stubGlobal('matchMedia', () => ({ matches: false }));
  window.history.replaceState(null, '', '/d/abc/plan?rev=b2b2b2b2#details');
  doc.set({ content: '', head: HEAD } as Doc);
  revisions.set([rev(HEAD, 'latest'), rev(OLD, 'first')]);
});

afterEach(() => {
  if (sidebar) void unmount(sidebar);
  sidebar = null;
  clearRevisionSelection();
  doc.set(null);
  revisions.set([]);
  viewMode.set('doc');
  diffRevisions.set(null);
  vi.unstubAllGlobals();
  vi.useRealTimers();
  window.history.replaceState(null, '', '/');
});

describe('Copy link to this revision', () => {
  it('is on every row of a hosted page, the latest revision included', async () => {
    show('/d/abc');
    expect(copyButtons()).toHaveLength(2);
    await copy(0);
    expect(writeText).toHaveBeenLastCalledWith(link(HEAD));
    await copy(1);
    expect(writeText).toHaveBeenLastCalledWith(link(OLD));
  });

  it('is not on a local page', () => {
    show('');
    expect(document.querySelectorAll('.revision-item')).toHaveLength(2);
    expect(copyButtons()).toHaveLength(0);
  });

  it('says that the link was copied, for a while', async () => {
    show('/d/abc');
    expect(status()).toBe('');
    await copy(1);
    expect(status()).toBe('Link to revision b2b2b2b2 copied');
    expect(copyButtons().map(b => b.title)).toEqual(['Copy link to this revision', 'Link copied']);
    await vi.advanceTimersByTimeAsync(1500);
    await copy(0);
    await vi.advanceTimersByTimeAsync(1500);
    expect(status()).toBe('Link to revision a1a1a1a1 copied');
    await vi.advanceTimersByTimeAsync(500);
    flushSync();
    expect(status()).toBe('');
  });

  it('shows the link if it can’t be copied', async () => {
    writeText.mockRejectedValueOnce(new Error('denied'));
    show('/d/abc');
    await copy(1);
    expect(status()).toBe('');
    expect(shownLink()!.value).toBe(link(OLD));
    expect(document.activeElement).toBe(shownLink());
    await copy(1);
    expect(shownLink()).toBeNull();
    expect(status()).toBe('Link to revision b2b2b2b2 copied');
  });

  it('shows the link where the browser has no clipboard', async () => {
    vi.stubGlobal('navigator', {});
    show('/d/abc');
    await copy(0);
    expect(shownLink()!.value).toBe(link(HEAD));
    copyButtons()[0].focus();
    await copy(0);
    expect(document.activeElement).toBe(shownLink());
  });

  it('selects all of the shown link at a click', async () => {
    writeText.mockRejectedValueOnce(new Error('denied'));
    show('/d/abc');
    await copy(1);
    const field = shownLink()!;
    const selected = () => field.value.slice(field.selectionStart!, field.selectionEnd!);
    expect(selected()).toBe(link(OLD));
    field.setSelectionRange(3, 3);
    field.click();
    expect(selected()).toBe(link(OLD));
  });

  it('doesn’t take the focus again when the list is reloaded', async () => {
    writeText.mockRejectedValueOnce(new Error('denied'));
    show('/d/abc');
    await copy(1);
    const list = get(revisions);
    revisions.set([]);
    flushSync();
    revisions.set(list);
    flushSync();
    expect(shownLink()!.value).toBe(link(OLD));
    expect(document.activeElement).not.toBe(shownLink());
  });

  it('neither shows nor picks the revision', async () => {
    show('/d/abc');
    const row = document.querySelectorAll<HTMLButtonElement>('.revision-item')[1];
    const picked = () => document.querySelectorAll('.revision-item[aria-pressed=true]').length;
    await copy(1);
    expect(getRevision).not.toHaveBeenCalled();
    expect(get(selectedRevision)).toBeNull();
    // The row itself does both, so the checks here would notice.
    row.click();
    await vi.advanceTimersByTimeAsync(0);
    expect(get(selectedRevision)).toBe(OLD);

    viewMode.set('diff');
    flushSync();
    await copy(1);
    expect(picked()).toBe(0);
    row.click();
    flushSync();
    expect(picked()).toBe(1);
  });
});
