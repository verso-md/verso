import { mount, unmount, flushSync } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import SyncBanner from '../components/SyncBanner.svelte';
import TopBar from '../components/TopBar.svelte';
import { syncStatus } from './stores';
import { settledNotice, type SettledMerge } from './syncNotice';
import type { SyncState } from './types';

describe('settledNotice', () => {
  const event = (settled: Partial<SettledMerge>): SettledMerge =>
    ({ lwwCount: 0, lwwLoser: null, wholeDocument: false, assetConflictCount: 0, ...settled });

  it('says nothing when nothing overlapped', () => {
    expect(settledNotice(event({}))).toBeNull();
  });

  it('counts edits and asset files', () => {
    expect(settledNotice(event({ lwwCount: 1, lwwLoser: '0123456789abcdef' })))
      .toBe('1 edit overlapped; the later version was kept. The discarded text is in revision 01234567');
    expect(settledNotice(event({ assetConflictCount: 2 }))).toBe('2 asset files overlapped; the later version was kept');
    expect(settledNotice(event({ lwwCount: 2, assetConflictCount: 1 }))).toBe('2 edits and 1 asset file overlapped; the later version was kept');
  });

  it('says when one side replaced the whole document', () => {
    const whole = event({ lwwCount: 1, lwwLoser: '0123456789abcdef', wholeDocument: true });
    const replaced = 'Too many lines changed to combine the two versions; the later one replaced the whole document';
    expect(settledNotice(whole)).toBe(`${replaced}. The discarded text is in revision 01234567`);
    expect(settledNotice({ ...whole, assetConflictCount: 1 }))
      .toBe(`${replaced}. 1 asset file overlapped; the later version was kept. The discarded text is in revision 01234567`);
  });
});

describe('sync state', () => {
  let app: Record<string, unknown> | undefined;

  function setStatus(state: SyncState, error: string | null) {
    syncStatus.set({ enabled: true, local_head: 'a', remote_head: 'b', state, last_synced_at: null, error });
  }

  function show(component: typeof SyncBanner | typeof TopBar) {
    app = mount(component, { target: document.body });
    flushSync();
  }

  beforeEach(() => {
    vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
    vi.stubGlobal('ResizeObserver', class { observe() {} unobserve() {} disconnect() {} });
  });

  afterEach(async () => {
    if (app) await unmount(app);
    app = undefined;
    syncStatus.set(null);
    vi.unstubAllGlobals();
  });

  it('shows why there is a conflict in the banner', () => {
    setStatus('conflict', 'run `verso merge doc.md abc`');
    show(SyncBanner);
    const text = document.querySelector('[role="alert"]')!.textContent;
    expect(text).toContain('Merge conflict: run `verso merge doc.md abc`');
    expect(text).not.toContain('paused');
  });

  it('says why syncing stopped, and nothing if it was never on', () => {
    const off = { enabled: false, local_head: 'a', remote_head: null, state: 'disabled' as const, last_synced_at: null };
    syncStatus.set({ ...off, error: 'the document was deleted from its server' });
    show(SyncBanner);
    expect(document.querySelector('.sync-banner')!.textContent).toContain('Not syncing: the document was deleted from its server');
    syncStatus.set({ ...off, error: null });
    flushSync();
    expect(document.querySelector('.sync-banner')).toBeNull();
  });

  it('marks a sync waiting for a commit as held, with the reason', () => {
    setStatus('behind', 'the file has uncommitted edits');
    show(TopBar);
    const indicator = document.querySelector('.sync-indicator')!;
    expect(indicator.classList.contains('held')).toBe(true);
    expect(indicator.getAttribute('aria-label')).toBe('sync behind: the file has uncommitted edits');

    // Behind with nothing in the way: under way, so it isn't held.
    setStatus('behind', null);
    flushSync();
    expect(indicator.classList.contains('held')).toBe(false);
    expect(indicator.classList.contains('syncing')).toBe(true);
    expect(indicator.getAttribute('aria-label')).toBe('sync behind');
  });
});
