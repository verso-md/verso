import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { get } from 'svelte/store';
import { DRAFT_KEPT_MESSAGE, DRAFT_UNSTORED_MESSAGE, clearDraft, draftDocKeys, draftDocPath, draftKey, listDrafts, pickDraft, releaseAdopted, restoredNotice, tabDraftKey, draftVersion, leaveEditNotice, loadDraft, draftPersisted, restorableDraft, saveDraft } from './editDraft';

beforeEach(() => {
  localStorage.clear();
});

afterEach(() => {
  vi.restoreAllMocks();
});

describe('draftKey', () => {
  it('separates documents by API prefix, workspace path, and filename', () => {
    const keys = new Set([
      draftKey(undefined, null, 'a.md'),
      draftKey(undefined, null, 'b.md'),
      draftKey(undefined, 'notes/a.md', 'a.md'),
      draftKey('/d/abc', null, 'a.md'),
      draftKey('/d/xyz', null, 'a.md'),
    ]);
    expect(keys.size).toBe(5);
  });

  it('treats a missing API prefix and workspace path the same as empty', () => {
    expect(draftKey(undefined, null, 'a.md')).toBe(draftKey(null, null, 'a.md'));
  });
});

describe('saveDraft / loadDraft / clearDraft', () => {
  const key = draftKey(undefined, null, 'doc.md');

  it('round-trips the text and its base revision', () => {
    expect(saveDraft(key, 'typed offline', 'rev1', 42)).toBe(true);
    expect(loadDraft(key)).toEqual({ content: 'typed offline', baseRev: 'rev1', savedAt: 42 });
  });

  it('round-trips the text the edits were made against', () => {
    // After a disk-merged save the base revision holds more than this text;
    // the draft must keep what the edit really started from.
    saveDraft(key, 'sent + typed', 'merged-rev', 42, undefined, undefined, 'sent');
    expect(loadDraft(key)).toEqual({ content: 'sent + typed', baseRev: 'merged-rev', savedAt: 42, baseContent: 'sent' });
  });

  it('omits an unknown base text', () => {
    saveDraft(key, 'x', 'rev1', 1, undefined, undefined, null);
    expect(loadDraft(key)).not.toHaveProperty('baseContent');
  });

  it('keeps a null base revision', () => {
    saveDraft(key, 'first words', null, 1);
    expect(loadDraft(key)?.baseRev).toBeNull();
  });

  it('returns null when there is no draft', () => {
    expect(loadDraft(key)).toBeNull();
  });

  it('clears a draft', () => {
    saveDraft(key, 'x', 'rev1');
    clearDraft(key);
    expect(loadDraft(key)).toBeNull();
  });

  it('ignores malformed stored values', () => {
    localStorage.setItem(key, 'not json');
    expect(loadDraft(key)).toBeNull();
    localStorage.setItem(key, JSON.stringify({ content: 3, baseRev: 'rev1' }));
    expect(loadDraft(key)).toBeNull();
    localStorage.setItem(key, JSON.stringify({ content: 'x', baseRev: 7 }));
    expect(loadDraft(key)).toBeNull();
  });

  it('bumps draftVersion when a draft is written or removed, not on a no-op clear', () => {
    const v0 = get(draftVersion);
    saveDraft(key, 'x', 'rev1');
    expect(get(draftVersion)).toBe(v0 + 1);
    clearDraft(key);
    expect(get(draftVersion)).toBe(v0 + 2);
    clearDraft(key);
    expect(get(draftVersion)).toBe(v0 + 2);
  });

  it('round-trips the editor origin', () => {
    saveDraft(key, 'x', 'rev1', 5, 'editor-a');
    expect(loadDraft(key)?.origin).toBe('editor-a');
  });

  it('keeps a save the server has not answered, unless what is stored is broken', () => {
    const save = { content: 'sent', baseRev: 'rev1', baseContent: 'old', message: '', identity: { name: 'Ann', email: 'ann@example.com' } };
    saveDraft(key, 'sent + typed', 'rev1', 42, undefined, undefined, 'old', save);
    expect(loadDraft(key)?.unconfirmedSave).toEqual(save);
    localStorage.setItem(key, JSON.stringify({ content: 'x', baseRev: 'rev1', savedAt: 1, unconfirmedSave: { content: 'sent' } }));
    expect(loadDraft(key)).toEqual({ content: 'x', baseRev: 'rev1', savedAt: 1 });
  });

  it('stores only the text if an unanswered save does not fit, and holds both in memory', () => {
    const save = { content: 'sent', baseRev: 'rev1', baseContent: 'old', message: '', identity: { name: 'Ann', email: 'ann@example.com' } };
    const setItem = Storage.prototype.setItem;
    const spy = vi.spyOn(Storage.prototype, 'setItem').mockImplementation(function (this: Storage, k, v) {
      if (v.includes('unconfirmedSave')) throw new DOMException('full', 'QuotaExceededError');
      setItem.call(this, k, v);
    });
    // False, so that a reload warns.
    expect(saveDraft(key, 'typed', 'rev1', 42, undefined, undefined, 'old', save)).toBe(false);
    spy.mockRestore();
    expect(draftPersisted(key)).toBe(false);
    expect(loadDraft(key)).toMatchObject({ content: 'typed', unconfirmedSave: save });
    expect(JSON.parse(localStorage.getItem(key)!)).toEqual({ content: 'typed', baseRev: 'rev1', baseContent: 'old', savedAt: 42 });
    clearDraft(key);
  });

  describe('when storage refuses the write (e.g. full)', () => {
    beforeEach(() => {
      vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
        throw new DOMException('full', 'QuotaExceededError');
      });
    });
    afterEach(() => {
      clearDraft(key);
    });

    it('reports it, and holds the draft in memory so it can still be restored', () => {
      expect(saveDraft(key, 'offline text', 'rev1', 9)).toBe(false);
      expect(draftPersisted(key)).toBe(false);
      expect(loadDraft(key)).toEqual({ content: 'offline text', baseRev: 'rev1', savedAt: 9 });
    });

    it('warns on reload while a draft is held only in memory', () => {
      saveDraft(key, 'offline text', 'rev1');
      const e = new Event('beforeunload', { cancelable: true });
      window.dispatchEvent(e);
      expect(e.defaultPrevented).toBe(true);
    });

    it('stops warning once the held draft is cleared', () => {
      saveDraft(key, 'offline text', 'rev1');
      clearDraft(key);
      expect(loadDraft(key)).toBeNull();
      const e = new Event('beforeunload', { cancelable: true });
      window.dispatchEvent(e);
      expect(e.defaultPrevented).toBe(false);
    });

    it('moves the draft back to storage once a write succeeds', () => {
      saveDraft(key, 'a', 'rev1');
      vi.restoreAllMocks();
      expect(saveDraft(key, 'ab', 'rev1', 3)).toBe(true);
      expect(JSON.parse(localStorage.getItem(key)!).content).toBe('ab');
      const e = new Event('beforeunload', { cancelable: true });
      window.dispatchEvent(e);
      expect(e.defaultPrevented).toBe(false);
    });
  });
});

describe('restorableDraft', () => {
  const draft = { content: 'edited', baseRev: 'rev1', savedAt: 0 };

  it('restores a draft edited from HEAD', () => {
    expect(restorableDraft(draft, 'rev1', 'original')).toBe(draft);
  });

  it('restores a draft edited from an older revision, so the save merges', () => {
    expect(restorableDraft(draft, 'rev2', 'newer')).toBe(draft);
  });

  it('skips a draft whose text already matches HEAD', () => {
    expect(restorableDraft(draft, 'rev2', 'edited')).toBeNull();
  });

  it('restores a draft whose base revision the loaded history lacks (the server checks it on save)', () => {
    expect(restorableDraft(draft, 'other', 'x')).toBe(draft);
  });

  it('restores a draft of a document with no revisions only while it still has none', () => {
    const fresh = { content: 'first words', baseRev: null, savedAt: 0 };
    expect(restorableDraft(fresh, null, '')).toBe(fresh);
    expect(restorableDraft(fresh, 'rev1', '')).toBeNull();
  });

  it('returns null without a draft', () => {
    expect(restorableDraft(null, 'rev1', 'x')).toBeNull();
  });
});

describe('leaveEditNotice', () => {
  it('says the edits were kept when the draft is stored and no save is running', () => {
    expect(leaveEditNotice({ stored: true, current: 'a', savingContent: null })).toBe(DRAFT_KEPT_MESSAGE);
  });

  it('stays quiet while a save of exactly this text is in flight (online "read" click)', () => {
    expect(leaveEditNotice({ stored: true, current: 'a', savingContent: 'a' })).toBeNull();
  });

  it('still says kept when text was typed after the in-flight save started', () => {
    expect(leaveEditNotice({ stored: true, current: 'ab', savingContent: 'a' })).toBe(DRAFT_KEPT_MESSAGE);
  });

  it('warns when the draft could not be stored', () => {
    expect(leaveEditNotice({ stored: false, current: 'a', savingContent: null })).toBe(DRAFT_UNSTORED_MESSAGE);
  });

  it('leaves the unstored warning to the in-flight save too, so it shows once', () => {
    expect(leaveEditNotice({ stored: false, current: 'a', savingContent: 'a' })).toBeNull();
  });
});

describe('draftDocPath', () => {
  const ws = [
    { local_id: 'notesId', path: 'notes.md', default: false },
    { local_id: 'demoId', path: 'demo.md', default: true },
  ];

  it('keys the default document by its path, so / and /d/<local_id> share a draft', () => {
    expect(draftDocPath(null, ws)).toBe('demo.md');
    expect(draftKey(undefined, draftDocPath(null, ws), 'demo.md'))
      .toBe(draftKey(undefined, draftDocPath('demoId', ws), 'demo.md'));
  });

  it('maps a local ID to its path, and is null outside a workspace', () => {
    expect(draftDocPath('notesId', ws)).toBe('notes.md');
    expect(draftDocPath(null, [])).toBeNull();
  });
});

describe('per-tab drafts', () => {
  const docKey = draftKey(undefined, null, 'doc.md');
  const tab1 = tabDraftKey(docKey, 'tab1');
  const tab2 = tabDraftKey(docKey, 'tab2');

  it('gives each tab its own slot, so two offline tabs keep both texts', () => {
    saveDraft(tab1, 'T1TEXT', 'rev1', 10);
    saveDraft(tab2, 'T2TEXT', 'rev1', 20);
    expect(listDrafts(docKey).map(d => d.draft.content)).toEqual(['T2TEXT', 'T1TEXT']);
  });

  it("doesn't list another document's drafts", () => {
    saveDraft(tabDraftKey(draftKey(undefined, null, 'other.md'), 'tab1'), 'x', 'rev1');
    saveDraft(tabDraftKey(draftKey(undefined, 'sub/doc.md', 'doc.md'), 'tab1'), 'y', 'rev1');
    expect(listDrafts(docKey)).toEqual([]);
  });

  it('opens this tab\'s own draft first, with the others waiting', () => {
    const drafts = [
      { key: tab2, draft: { content: 'T2TEXT', baseRev: 'rev1', savedAt: 20 } },
      { key: tab1, draft: { content: 'T1TEXT', baseRev: 'rev1', savedAt: 10 } },
    ];
    expect(pickDraft(drafts, tab1, 'rev1', 'base')).toEqual({
      draft: drafts[1].draft, adoptFrom: null, waiting: 1, stale: [],
    });
  });

  it("takes over the newest other tab's draft when this tab has none", () => {
    const drafts = [
      { key: tab2, draft: { content: 'T2TEXT', baseRev: 'rev1', savedAt: 20 } },
      { key: tab1, draft: { content: 'T1TEXT', baseRev: 'rev1', savedAt: 10 } },
    ];
    const pick = pickDraft(drafts, tabDraftKey(docKey, 'tab3'), 'rev1', 'base');
    expect(pick.draft?.content).toBe('T2TEXT');
    expect(pick.adoptFrom).toBe(tab2);
    expect(pick.waiting).toBe(1);
  });

  it('reports drafts already matching HEAD as stale, and opens none of them', () => {
    const drafts = [{ key: tab2, draft: { content: 'saved', baseRev: 'rev1', savedAt: 1 } }];
    expect(pickDraft(drafts, tab1, 'rev2', 'saved')).toEqual({ draft: null, adoptFrom: null, waiting: 0, stale: [tab2] });
  });

  it('re-checks drafts when another tab changes storage', () => {
    const v0 = get(draftVersion);
    window.dispatchEvent(new StorageEvent('storage', { key: tab2 }));
    expect(get(draftVersion)).toBe(v0 + 1);
    window.dispatchEvent(new StorageEvent('storage', { key: 'unrelated' }));
    expect(get(draftVersion)).toBe(v0 + 1);
  });
});

describe('restoredNotice', () => {
  const draft = { content: 'x', baseRev: 'rev1', savedAt: 0 };

  it('is short when the draft is on HEAD and nothing else waits', () => {
    expect(restoredNotice(draft, 'rev1', 0)).toBe('Restored your unsaved edits.');
  });

  it('says when the draft was made on an older revision', () => {
    expect(restoredNotice(draft, 'rev2', 0)).toMatch(/older revision; saving merges/);
  });

  it('says when other tabs left drafts too', () => {
    expect(restoredNotice(draft, 'rev1', 1)).toMatch(/Another tab left a draft/);
    expect(restoredNotice(draft, 'rev1', 2)).toMatch(/2 more drafts/);
  });
});

describe('draftDocKeys', () => {
  const ws = [
    { local_id: 'notesId', path: 'notes.md', default: false },
    { local_id: 'demoId', path: 'demo.md', default: true },
  ];

  it('lists every key of the default document, canonical first', () => {
    const keys = draftDocKeys(undefined, null, ws, 'demo.md');
    expect(keys[0]).toBe(draftKey(undefined, 'demo.md', 'demo.md'));
    expect(keys).toContain(draftKey(undefined, null, 'demo.md'));
    expect(draftDocKeys(undefined, 'demoId', ws, 'demo.md').sort()).toEqual([...keys].sort());
  });

  it('finds a draft written at / before the workspace list loaded', () => {
    // Written while workspaceDocs was still empty: keyed without a path.
    saveDraft(tabDraftKey(draftKey(undefined, draftDocPath(null, []), 'demo.md'), 'early'), 'typed early', 'rev1');
    expect(listDrafts(draftDocKeys(undefined, null, ws, 'demo.md')).map(d => d.draft.content)).toEqual(['typed early']);
    expect(listDrafts(draftDocKeys(undefined, 'demoId', ws, 'demo.md')).map(d => d.draft.content)).toEqual(['typed early']);
  });

  it('finds a draft of a document opened by local ID before the workspace list loads', () => {
    saveDraft(tabDraftKey(draftKey(undefined, 'notes.md', 'notes.md'), 'earlier'), 'typed earlier', 'rev1');
    expect(listDrafts(draftDocKeys(undefined, 'notesId', [], 'notes.md', 'notes.md')).map(d => d.draft.content)).toEqual(['typed earlier']);
  });

  it('shares a draft between / and /d/<local_id> on a single-document server', () => {
    // Its workspace list is always empty.
    const key = (docId: string | null) => draftKey(undefined, draftDocPath(docId, [], 'demo'), 'demo.md');
    expect(key(null)).toBe(key('demoId'));
    saveDraft(tabDraftKey(key(null), 'tab'), 'typed at /', 'rev1');
    for (const docId of [null, 'demoId']) {
      expect(listDrafts(draftDocKeys(undefined, docId, [], 'demo.md', 'demo')).map(d => d.draft.content)).toEqual(['typed at /']);
    }
  });

  it('still finds a draft that an older version saved at / without a path', () => {
    saveDraft(tabDraftKey(draftKey(undefined, null, 'demo.md'), 'old'), 'typed before', 'rev1');
    expect(listDrafts(draftDocKeys(undefined, null, [], 'demo.md', 'demo')).map(d => d.draft.content)).toEqual(['typed before']);
  });

  it('keeps a non-default document apart from the one at /', () => {
    expect(draftDocKeys(undefined, 'notesId', ws, 'notes.md')).toEqual([draftKey(undefined, 'notes.md', 'notes.md')]);
  });
});

describe('adopting another tab\'s draft', () => {
  const docKey = draftKey(undefined, null, 'doc.md');
  const src = tabDraftKey(docKey, 'tab1');
  const mine = tabDraftKey(docKey, 'tab2');

  it('round-trips where a draft was copied from', () => {
    saveDraft(mine, 'T1TEXT', 'rev1', 1, 'ed', { key: src, content: 'T1TEXT' });
    expect(loadDraft(mine)?.adoptedFrom).toEqual({ key: src, content: 'T1TEXT' });
  });

  it("doesn't count the copied-from slot as another waiting draft", () => {
    const drafts = [
      { key: mine, draft: { content: 'T1TEXT more', baseRev: 'rev1', savedAt: 2, adoptedFrom: { key: src, content: 'T1TEXT' } } },
      { key: src, draft: { content: 'T1TEXT', baseRev: 'rev1', savedAt: 1 } },
    ];
    expect(pickDraft(drafts, mine, 'rev1', 'base').waiting).toBe(0);
  });

  it('still counts the source slot once its tab has written newer text', () => {
    const drafts = [
      { key: src, draft: { content: 'T1TEXT newer', baseRev: 'rev1', savedAt: 3 } },
      { key: mine, draft: { content: 'T1TEXT', baseRev: 'rev1', savedAt: 2, adoptedFrom: { key: src, content: 'T1TEXT' } } },
    ];
    expect(pickDraft(drafts, mine, 'rev1', 'base').waiting).toBe(1);
  });

  it('releases the source slot after a save only if it is unchanged', () => {
    saveDraft(src, 'T1TEXT', 'rev1');
    releaseAdopted({ key: src, content: 'T1TEXT' });
    expect(loadDraft(src)).toBeNull();

    saveDraft(src, 'T1TEXT newer', 'rev1');
    releaseAdopted({ key: src, content: 'T1TEXT' });
    expect(loadDraft(src)?.content).toBe('T1TEXT newer');
    releaseAdopted(undefined);
  });
});
