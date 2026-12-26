import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { get } from 'svelte/store';
import { AuthorChangedError, DocumentFullError, type DocEdit, type DocEditsResult, type WriteIdentity } from './api';
import { isChecked, taskMarkers } from './taskList';
import { createTaskToggles, FLUSH_AFTER_MS, MAX_EDITS, REFRESH_TIMEOUT_MS, resultShown, type Author } from './taskToggles';

const MD = '- [ ] passport\n- [ ] socks\n- [x] map\n- [ ] socks\n';
const ANN: WriteIdentity = { name: 'Ann', email: 'ann@x.org' };

interface Sent {
  docId: string | null; base: string; edits: DocEdit[]; message: string; identity?: WriteIdentity;
  ok(content: string, rev: string, rejected?: number[]): Promise<void>;
  conflict(content: string): Promise<void>;
  fail(e: unknown): Promise<void>;
}

const flushPromises = async () => { await vi.advanceTimersByTimeAsync(0); };

function setup(opts: {
  identity?: WriteIdentity | null;
  liveUpdates?: boolean;
  /** What the server says it holds; by default, what is on screen. */
  refresh?: () => Promise<{ content: string; head: string } | null>;
  /** Instead of bringing the page up to date at once. */
  applied?: (result: DocEditsResult, setDoc: (content: string, head: string) => void) => Promise<{ content: string; head: string } | null>;
} = {}) {
  let identity = opts.identity === undefined ? ANN : opts.identity;
  const sent: Sent[] = [];
  const toasts: { message: string; retry?: () => void }[] = [];
  const saved: string[] = [];
  const docs = new Map<string | null, { content: string; head: string }>();
  let open: string | null = null;
  const toggles = createTaskToggles({
    send: (docId, base, edits, message, who) => new Promise<DocEditsResult>((resolve, reject) => {
      sent.push({
        docId, base, edits, message, identity: who,
        ok: (content, rev_id, rejected = []) => {
          resolve({ rev_id, content, rejected: rejected.map(index => ({ index, reason: 'not_found' })) });
          return flushPromises();
        },
        conflict: content => {
          resolve({ rev_id: null, content, rejected: edits.map((_, index) => ({ index, reason: 'not_found' })) });
          return flushPromises();
        },
        fail: e => { reject(e); return flushPromises(); },
      });
    }),
    // As in taskSaving.ts: a configured author wins.
    identity: author => author ? { name: author.name, email: author.email, configured: true } : identity,
    applied: async result => {
      if (opts.applied) return opts.applied(result, setDoc);
      if (!result.rev_id) return null;
      if (opts.liveUpdates !== false) setDoc(result.content!, result.rev_id);
      return { content: result.content!, head: result.rev_id };
    },
    refresh: async docId => {
      if (!opts.refresh) return docs.get(docId) ?? null;
      const latest = await opts.refresh();
      if (latest) setDoc(latest.content, latest.head);
      return latest;
    },
    saved: rev => saved.push(rev),
    notify: (message, retry) => toasts.push({ message, retry }),
  });
  let shown = MD;
  const setDoc = (content: string, rev: string, author: Author | null = null) => {
    shown = content;
    docs.set(open, { content, head: rev });
    toggles.setDoc(content, rev, author);
  };
  setDoc(MD, 'r1');
  return {
    toggles: { ...toggles, switchDoc: (id: string | null) => { open = id; toggles.switchDoc(id); } },
    sent, toasts, saved, setDoc,
    setIdentity: (id: WriteIdentity | null) => { identity = id; },
    /** Set the nth task of the text on screen. */
    tick: (n: number, checked = true) => toggles.toggle(shown, taskMarkers(shown)[n], checked),
    boxes: () => taskMarkers(shown).map(o => isChecked(toggles.shown(shown), o)),
    state: () => get(toggles.state),
  };
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.spyOn(console, 'error').mockImplementation(() => {});
});
afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe('batching', () => {
  it('sends one request 10s after the last toggle', async () => {
    const t = setup();
    t.tick(0);
    expect(t.boxes()).toEqual([true, false, true, false]);
    expect(t.state().saving).toBe(true);
    vi.advanceTimersByTime(FLUSH_AFTER_MS - 1);
    t.tick(2, false);
    vi.advanceTimersByTime(FLUSH_AFTER_MS - 1);
    expect(t.sent).toEqual([]);
    vi.advanceTimersByTime(1);
    expect(t.sent).toHaveLength(1);
    expect(t.sent[0]).toMatchObject({ base: 'r1', message: 'Check 1 item, uncheck 1', identity: ANN });
    expect(t.sent[0].edits.map(e => [e.anchor.exact, e.replacement])).toEqual([[' ', 'x'], ['x', ' ']]);
    expect(t.state().saving).toBe(true);

    const after = '- [x] passport\n- [ ] socks\n- [ ] map\n- [ ] socks\n';
    await t.sent[0].ok(after, 'r2');
    expect(t.state().saving).toBe(false);
    expect(t.saved).toEqual(['r2']);
    expect(t.toasts).toEqual([]);
  });

  it('sends nothing when a toggle is undone', () => {
    const t = setup();
    t.tick(0);
    t.tick(0, false);
    expect(t.state().saving).toBe(false);
    vi.advanceTimersByTime(FLUSH_AFTER_MS * 2);
    t.toggles.flush({ urgent: true, leaving: true });
    expect(t.sent).toEqual([]);
  });

  it('flushes early, once', () => {
    const t = setup();
    t.tick(0);
    t.toggles.flush();
    expect(t.sent[0].message).toBe('Check "passport"');
    vi.advanceTimersByTime(FLUSH_AFTER_MS);
    expect(t.sent).toHaveLength(1);
  });

  it('anchors the second of two identical items where it is', () => {
    const t = setup();
    t.tick(3);
    t.toggles.flush();
    const { anchor } = t.sent[0].edits[0];
    expect(anchor.start).toBe(MD.lastIndexOf('[ ] socks') + 1);
    expect(anchor.prefix.endsWith('- [x] map\n- [')).toBe(true);
  });

  it('counts anchor offsets in Unicode scalars', () => {
    const t = setup();
    t.setDoc('# 🧳🧳\n\n- [ ] 靴下🧦\n', 'r2');
    t.tick(0);
    t.toggles.flush();
    expect(t.sent[0].edits[0].anchor).toMatchObject({ start: 9, end: 10, exact: ' ', suffix: '] 靴下🧦\n' });
  });

  it('holds the next batch until the one before it lands, unless the page is going away', async () => {
    const t = setup();
    t.tick(0);
    t.toggles.flush();
    t.tick(1);
    t.toggles.flush();
    expect(t.sent).toHaveLength(1);
    await t.sent[0].ok(MD.replace('[ ] passport', '[x] passport'), 'r2');
    expect(t.sent).toHaveLength(2);
    expect(t.sent[1].base).toBe('r2');

    t.tick(3);
    t.toggles.flush({ urgent: true });
    expect(t.sent).toHaveLength(3);
    // Anchored in the text the batch before it makes.
    expect(t.sent[2].edits[0].anchor.prefix).toBe('- [x] passport\n- [x] socks\n- [x] map\n- [');
  });

  it('unticks an item whose tick is still being saved', async () => {
    const t = setup();
    t.tick(0);
    t.toggles.flush();
    t.tick(0, false);
    expect(t.boxes()[0]).toBe(false);
    t.toggles.flush();
    await t.sent[0].ok(MD.replace('[ ] passport', '[x] passport'), 'r2');
    expect(t.sent[1].edits[0]).toMatchObject({ anchor: { exact: 'x' }, replacement: ' ' });
  });

  it('keeps an untick made while the tick was saving, when the page hears nothing new', async () => {
    // An older revision on screen, say, or the editor holding unsaved text.
    const t = setup({ liveUpdates: false });
    t.tick(0);
    t.toggles.flush();
    t.tick(0, false);
    t.toggles.flush();
    await t.sent[0].ok(MD.replace('[ ] passport', '[x] passport'), 'r2');
    expect(t.sent).toHaveLength(2);
    expect(t.sent[1]).toMatchObject({ base: 'r2', edits: [{ anchor: { exact: 'x' }, replacement: ' ' }] });
    expect(t.state().saving).toBe(true);
  });

  it('keeps an untick made while saving when an older update came in meanwhile', async () => {
    const t = setup({ liveUpdates: false });
    t.tick(0);
    t.toggles.flush();
    // Someone else unticks the map before the commit.
    t.setDoc(MD.replace('[x] map', '[ ] map'), 'r2');
    t.tick(0, false);
    t.toggles.flush();
    await t.sent[0].ok(MD.replace('[ ] passport', '[x] passport').replace('[x] map', '[ ] map'), 'r3');
    expect(t.sent).toHaveLength(2);
    expect(t.sent[1]).toMatchObject({ base: 'r3', edits: [{ anchor: { exact: 'x' }, replacement: ' ' }] });
  });

  it('stays on the newer commit when batches are answered out of order', async () => {
    const t = setup({ liveUpdates: false });
    t.tick(0);
    t.toggles.flush({ urgent: true });
    t.tick(1);
    t.toggles.flush({ urgent: true });
    const both = MD.replace('[ ] passport', '[x] passport').replace('[ ] socks', '[x] socks');
    await t.sent[1].ok(both, 'r3');
    await t.sent[0].ok(MD.replace('[ ] passport', '[x] passport'), 'r2');
    expect(t.toggles.toggle(both, taskMarkers(both)[2], false)).toBe(true);
    t.toggles.flush();
    expect(t.sent[2].base).toBe('r3');
  });

  it('holds the boxes until the page shows the commit', async () => {
    let finish!: () => void;
    const t = setup({
      applied: (result, setDoc) => new Promise(resolve => {
        finish = () => { setDoc(result.content!, result.rev_id!); resolve({ content: result.content!, head: result.rev_id! }); };
      }),
    });
    t.tick(0);
    t.toggles.flush();
    const after = MD.replace('[ ] passport', '[x] passport');
    await t.sent[0].ok(after, 'r2');
    // The response is in, the page still shows the text before it.
    expect(t.boxes()).toEqual([true, false, true, false]);
    expect(t.tick(1)).toBe(true);
    expect(t.saved).toEqual([]);
    finish();
    await flushPromises();
    expect(t.boxes()).toEqual([true, true, true, false]);
    expect(t.saved).toEqual(['r2']);
  });

  it.each([['shown', true], ['buffered', false]])('stays on a newer revision than its commit, %s', async (_, onScreen) => {
    // Someone else committed after the batch; the page heard of neither until it asked.
    const saved = MD.replace('[ ] passport', '[x] passport');
    const newer = `# Trip\n\n${saved}`;
    const t = setup({
      applied: async (_result, setDoc) => {
        if (onScreen) setDoc(newer, 'r3');
        return { content: newer, head: 'r3' };
      },
    });
    t.tick(0);
    t.toggles.flush();
    t.tick(1);
    await t.sent[0].ok(saved, 'r2');
    if (onScreen) {
      expect(t.boxes()).toEqual([true, true, true, false]);
      expect(t.tick(3)).toBe(true);
    }
    t.toggles.flush();
    expect(t.sent[1].base).toBe('r3');
    expect(t.sent[1].edits[0].anchor.start).toBe(newer.indexOf('[ ] socks') + 1);
  });

  it('splits more toggles than the server takes', async () => {
    const t = setup();
    const many = '- [ ] a\n'.repeat(MAX_EDITS + 5);
    t.setDoc(many, 'r2');
    for (let i = 0; i < MAX_EDITS + 5; i++) t.tick(i);
    t.toggles.flush();
    expect(t.sent.map(s => s.edits.length)).toEqual([MAX_EDITS]);
    await t.sent[0].ok('- [x] a\n'.repeat(MAX_EDITS) + '- [ ] a\n'.repeat(5), 'r3');
    expect(t.sent.map(s => s.edits.length)).toEqual([MAX_EDITS, 5]);
  });

  it('ignores a toggle on text that is not the latest', () => {
    const t = setup();
    expect(t.toggles.toggle('- [ ] old\n', 3, true)).toBe(false);
    expect(t.state().saving).toBe(false);
  });
});

describe('live updates', () => {
  it('keeps pending ticks on their items', () => {
    const t = setup();
    t.tick(3);
    t.setDoc(`# New\n\n${MD.replace('[ ] passport', '[x] passport')}`, 'r2');
    expect(t.boxes()).toEqual([true, false, true, true]);
    t.toggles.flush();
    expect(t.sent[0].base).toBe('r2');
    expect(t.sent[0].edits).toHaveLength(1);
  });

  it('drops a tick someone else already made', () => {
    const t = setup();
    t.tick(0);
    t.setDoc(MD.replace('[ ] passport', '[x] passport'), 'r2');
    expect(t.state().saving).toBe(false);
    expect(t.toasts).toEqual([]);
  });

  it('explains a tick whose item is gone', () => {
    const t = setup();
    t.tick(0);
    t.setDoc(MD.replace('- [ ] passport\n', ''), 'r2');
    expect(t.state().saving).toBe(false);
    expect(t.toasts.map(x => x.message)).toEqual(['1 item was changed by someone else']);
  });

  it('does not flicker when the update arrives before the response', async () => {
    const t = setup();
    t.tick(0);
    t.toggles.flush();
    const after = MD.replace('[ ] passport', '[x] passport');
    t.setDoc(after, 'r2');
    expect(t.boxes()[0]).toBe(true);
    await t.sent[0].ok(after, 'r2');
    expect(t.boxes()[0]).toBe(true);
    expect(t.sent).toHaveLength(1);
  });
});

describe('failures', () => {
  it('reverts the boxes and offers Retry', async () => {
    const t = setup();
    t.tick(0);
    t.tick(1);
    t.toggles.flush();
    await t.sent[0].fail(new TypeError('Failed to fetch'));
    expect(t.boxes()).toEqual([false, false, true, false]);
    expect(t.state().saving).toBe(false);
    expect(t.toasts[0].message).toBe('Couldn’t reach the server. 2 items not saved.');

    // The document moved on before Retry.
    t.setDoc(`intro\n\n${MD}`, 'r2');
    t.toasts[0].retry!();
    await flushPromises();
    expect(t.boxes()).toEqual([true, true, true, false]);
    expect(t.sent[1]).toMatchObject({ base: 'r2', message: 'Check 2 items' });
  });

  it('keeps a newer toggle of a box that failed to save', async () => {
    const t = setup();
    t.tick(0);
    t.toggles.flush();
    t.tick(0, false);
    await t.sent[0].fail(new Error('500'));
    expect(t.toasts).toEqual([]);
    expect(t.state().saving).toBe(false);
  });

  describe('when a tick lands but its answer is lost, and the page hears nothing', () => {
    const landed = { content: MD.replace('[ ] passport', '[x] passport'), head: 'r2' };

    it('still sends the untick made meanwhile', async () => {
      const t = setup({ refresh: async () => landed });
      t.tick(0);
      t.toggles.flush();
      t.tick(0, false);
      t.toggles.flush();
      await t.sent[0].fail(new TypeError('Failed to fetch'));
      expect(t.toasts).toEqual([]);
      expect(t.sent).toHaveLength(2);
      expect(t.sent[1]).toMatchObject({ base: 'r2', edits: [{ anchor: { exact: 'x' }, replacement: ' ' }] });
    });

    it.each([['fails', async () => null], ['hangs', () => new Promise<null>(() => {})]])(
      'offers Retry for the untick when looking it up %s', async (_, unreachable) => {
        let refresh: () => Promise<typeof landed | null> = unreachable;
        const t = setup({ refresh: () => refresh() });
        t.tick(0);
        t.toggles.flush();
        t.tick(0, false);
        await t.sent[0].fail(new TypeError('Failed to fetch'));
        await vi.advanceTimersByTimeAsync(REFRESH_TIMEOUT_MS);
        expect(t.toasts.map(x => x.message)).toEqual(['Couldn’t reach the server. 1 item not saved.']);
        expect(t.state().saving).toBe(false);
        // Still unreachable: offered again.
        t.toasts[0].retry!();
        expect(t.state().saving).toBe(true);
        await vi.advanceTimersByTimeAsync(REFRESH_TIMEOUT_MS);
        expect(t.toasts).toHaveLength(2);
        expect(t.sent).toHaveLength(1);

        refresh = async () => landed;
        t.toasts[1].retry!();
        await flushPromises();
        expect(t.sent[1]).toMatchObject({ base: 'r2', edits: [{ anchor: { exact: 'x' }, replacement: ' ' }] });
      });

    it('says nothing once it sees the tick there', async () => {
      const t = setup({ refresh: async () => landed });
      t.tick(0);
      t.toggles.flush();
      await t.sent[0].fail(new TypeError('Failed to fetch'));
      expect(t.toasts).toEqual([]);
      expect(t.boxes()[0]).toBe(true);
    });
  });

  it('says nothing when the live update shows the failed request landed', async () => {
    const t = setup();
    t.tick(0);
    t.toggles.flush();
    t.setDoc(MD.replace('[ ] passport', '[x] passport'), 'r2');
    await t.sent[0].fail(new DOMException('timed out', 'TimeoutError'));
    expect(t.toasts).toEqual([]);
  });

  it('offers no Retry for a tick undone in a later request', async () => {
    const t = setup();
    t.tick(0);
    t.toggles.flush();
    t.tick(0, false);
    t.toggles.flush({ urgent: true });
    expect(t.sent).toHaveLength(2);
    await t.sent[0].fail(new Error('500'));
    expect(t.toasts).toEqual([]);
  });

  it.each([['saved', true], ['failed too', false]])('offers no Retry for a tick whose untick already %s', async (_, landed) => {
    const t = setup();
    t.tick(0);
    t.toggles.flush();
    t.tick(0, false);
    t.toggles.flush({ urgent: true });
    if (landed) await t.sent[1].ok(MD, 'r3');
    else await t.sent[1].fail(new TypeError('Failed to fetch'));
    if (landed) expect(t.boxes()[0]).toBe(false);
    const before = t.toasts.length;
    await t.sent[0].fail(new TypeError('Failed to fetch'));
    expect(t.toasts).toHaveLength(before);
    // The untick's own Retry, if any, asks for what is there already.
    t.toasts[0]?.retry!();
    await flushPromises();
    expect(t.boxes()[0]).toBe(false);
    expect(t.sent).toHaveLength(2);
    expect(t.state().saving).toBe(false);
  });

  it('retries only what was not toggled again since', async () => {
    const t = setup();
    t.tick(0);
    t.tick(1);
    t.toggles.flush();
    await t.sent[0].fail(new TypeError('Failed to fetch'));
    t.tick(0);
    t.toggles.flush();
    await t.sent[1].ok(MD.replace('[ ] passport', '[x] passport'), 'r2');
    t.tick(0, false);
    t.toggles.flush();
    await t.sent[2].ok(MD, 'r3');
    t.toasts[0].retry!();
    await flushPromises();
    expect(t.boxes()).toEqual([false, true, true, false]);
    expect(t.sent[3]).toMatchObject({ message: 'Check "socks"' });
  });

  it('says the server could not be reached when it took too long', async () => {
    const t = setup();
    t.tick(0);
    t.toggles.flush();
    await t.sent[0].fail(new DOMException('signal timed out', 'TimeoutError'));
    expect(t.toasts[0].message).toBe('Couldn’t reach the server. 1 item not saved.');
  });

  it('offers no Retry for a full document', async () => {
    const t = setup();
    t.tick(0);
    t.toggles.flush();
    await t.sent[0].fail(new DocumentFullError('This document is full.'));
    expect(t.toasts).toEqual([{ message: 'This document is full.', retry: undefined }]);
  });

  it('reverts rejected edits and keeps the rest', async () => {
    const t = setup();
    t.tick(0);
    t.tick(1);
    t.toggles.flush();
    const after = MD.replace('[ ] passport', '[ ] visa').replace('[ ] socks', '[x] socks');
    await t.sent[0].ok(after, 'r2', [0]);
    expect(t.toasts).toEqual([{ message: '1 item was changed by someone else' }]);
    expect(t.boxes()).toEqual([false, true, true, false]);
    expect(t.saved).toEqual(['r2']);
  });

  it('says nothing when a rejected item is already as wanted', async () => {
    const t = setup();
    t.tick(0);
    t.toggles.flush();
    await t.sent[0].conflict(MD.replace('[ ] passport', '[x] passport'));
    expect(t.toasts).toEqual([]);
  });

  it('explains when every edit is rejected', async () => {
    const t = setup();
    t.tick(0);
    t.tick(1);
    t.toggles.flush();
    await t.sent[0].conflict('# Started over\n');
    expect(t.toasts.map(x => x.message)).toEqual(['2 items were changed by someone else']);
    expect(t.boxes()).toEqual([false, false, true, false]);
  });
});

describe('resultShown', () => {
  const ticked = MD.replace('[ ] passport', '[x] passport');
  const result = { rev_id: 'r1', content: ticked, rejected: [] };

  it('needs the text as well as the revision', () => {
    // verso serve: the request only undid a change to the file, so HEAD didn't move.
    expect(resultShown({ head: 'r1', content: MD }, result)).toBe(false);
    expect(resultShown({ head: 'r1', content: ticked }, result)).toBe(true);
    expect(resultShown({ head: 'r0', content: ticked }, result)).toBe(false);
    expect(resultShown({ head: 'r1', content: ticked }, { ...result, rev_id: null })).toBe(false);
    expect(resultShown(null, result)).toBe(false);
  });

  it('lets boxes follow a result at the same revision', async () => {
    const t = setup({ liveUpdates: false });
    t.tick(0);
    t.toggles.flush();
    await t.sent[0].ok(ticked, 'r1');
    // The page reloads the document, since resultShown says it isn't shown yet.
    t.setDoc(ticked, 'r1');
    expect(t.boxes()[0]).toBe(true);
    expect(t.tick(1)).toBe(true);
  });
});

describe('identity', () => {
  it('asks when the batch is sent, not when a box is ticked', () => {
    const t = setup({ identity: null });
    t.tick(0);
    expect(t.state()).toEqual({ saving: true, needsIdentity: false });
    vi.advanceTimersByTime(FLUSH_AFTER_MS);
    expect(t.state()).toEqual({ saving: true, needsIdentity: true });
    expect(t.sent).toEqual([]);
    // Ticking goes on meanwhile.
    t.tick(1);
    t.setIdentity(ANN);
    t.toggles.identityAnswered();
    expect(t.state().needsIdentity).toBe(false);
    expect(t.sent[0]).toMatchObject({ message: 'Check 2 items', identity: ANN });
  });

  it('saves as anonymous when dismissed, and does not ask again', async () => {
    const t = setup({ identity: null });
    t.tick(0);
    t.toggles.flush();
    t.toggles.identityAnswered(true);
    expect(t.sent[0].identity).toBeUndefined();
    await t.sent[0].ok(MD.replace('[ ] passport', '[x] passport'), 'r2');
    t.setDoc(MD.replace('[ ] passport', '[x] passport'), 'r2');
    t.tick(1);
    t.toggles.flush();
    expect(t.state().needsIdentity).toBe(false);
    expect(t.sent).toHaveLength(2);
  });

  it('stops asking when the ticks are undone', () => {
    const t = setup({ identity: null });
    t.tick(0);
    t.toggles.flush();
    t.tick(0, false);
    expect(t.state()).toEqual({ saving: false, needsIdentity: false });
  });

  it('saves without a name when the page is closing', () => {
    const t = setup({ identity: null });
    t.tick(0);
    t.toggles.flush({ urgent: true });
    expect(t.sent).toEqual([]);
    t.toggles.flush({ urgent: true, leaving: true });
    expect(t.sent).toHaveLength(1);
  });
});

describe('switching documents', () => {
  it('saves the ticks to the document they were made in', async () => {
    const t = setup();
    t.toggles.switchDoc('A');
    t.setDoc(MD, 'a1');
    t.tick(0);
    t.toggles.switchDoc('B');
    expect(t.sent[0]).toMatchObject({ docId: 'A', base: 'a1' });
    // Nothing to tick until the new document has loaded.
    expect(t.tick(0)).toBe(false);
    t.setDoc(MD, 'b1');
    expect(t.boxes()[0]).toBe(false);

    await t.sent[0].fail(new TypeError('Failed to fetch'));
    expect(t.state().saving).toBe(false);
    t.toasts[0].retry!();
    await flushPromises();
    expect(t.sent[1]).toMatchObject({ docId: 'A', base: 'a1' });
    await t.sent[1].ok(MD.replace('[ ] passport', '[x] passport'), 'a2');
    // The open document is untouched.
    expect(t.boxes()[0]).toBe(false);
    expect(t.saved).toEqual([]);
    expect(t.state().saving).toBe(false);
  });

  it('keeps ticks that wait for an identity', () => {
    const t = setup({ identity: null });
    t.tick(0);
    t.toggles.switchDoc('B');
    expect(t.state().needsIdentity).toBe(true);
    t.setDoc('other\n', 'b1');
    t.toggles.identityAnswered(true);
    expect(t.sent[0]).toMatchObject({ docId: null, base: 'r1' });
  });

  it('gives back unsaved ticks on returning to their document', () => {
    const t = setup({ identity: null });
    t.tick(0);
    t.toggles.flush();
    t.toggles.switchDoc('B');
    t.setDoc('other\n', 'b1');
    t.toggles.switchDoc(null);
    t.setDoc(MD, 'r1');
    expect(t.boxes()[0]).toBe(true);
    t.tick(0, false);
    expect(t.state()).toEqual({ saving: false, needsIdentity: false });
  });

  it('retries as the new author after a save was refused because the author changed', async () => {
    const t = setup();
    const author = (id: string, name: string) => ({
      id, name, email: `${name}@x.org`, source: 'git' as const, source_name: 'git config', document_config: '.verso.a/config.toml',
    });
    t.toggles.switchDoc('A');
    t.setDoc(MD, 'a1', author('u1', 'Al'));
    t.tick(0);
    t.toggles.switchDoc('B');
    expect(t.sent[0]).toMatchObject({ docId: 'A', identity: { name: 'Al' } });
    await t.sent[0].fail(new AuthorChangedError(author('u2', 'Bo')));
    expect(t.toasts[0].message).toContain('The author is now Bo <Bo@x.org>');
    t.toasts[0].retry!();
    await flushPromises();
    expect(t.sent[1]).toMatchObject({ docId: 'A', identity: { name: 'Bo' } });
  });

  it('saves as the author of the document the ticks were made in', async () => {
    const t = setup();
    t.toggles.switchDoc('A');
    t.setDoc(MD, 'a1');
    t.tick(0);
    t.toggles.switchDoc('B');
    t.setDoc(MD, 'b1', {
      id: 'u1', name: 'Bo', email: 'bo@x.org', source: 'git', source_name: 'git config', document_config: '.verso.b/config.toml',
    });
    await t.sent[0].fail(new TypeError('Failed to fetch'));
    t.toasts[0].retry!();
    await flushPromises();
    expect(t.sent[1]).toMatchObject({ docId: 'A', identity: ANN });
    t.tick(0);
    t.toggles.flush();
    expect(t.sent[2]).toMatchObject({ docId: 'B', identity: { name: 'Bo', configured: true } });
  });
});

describe('saveOpen', () => {
  it('waits until the ticks are saved and shown', async () => {
    const t = setup();
    t.tick(0);
    let done = false;
    void t.toggles.saveOpen(5000).then(() => { done = true; });
    expect(t.sent).toHaveLength(1);
    await flushPromises();
    expect(done).toBe(false);
    await t.sent[0].ok(MD.replace('[ ] passport', '[x] passport'), 'r2');
    expect(done).toBe(true);
  });

  it('does not wait for the reader\'s name, nor forever', async () => {
    const t = setup({ identity: null });
    t.tick(0);
    let done = false;
    void t.toggles.saveOpen(5000).then(() => { done = true; });
    await flushPromises();
    expect(done).toBe(true);

    t.setIdentity(ANN);
    t.toggles.identityAnswered();
    done = false;
    void t.toggles.saveOpen(5000).then(() => { done = true; });
    await vi.advanceTimersByTimeAsync(4999);
    expect(done).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    expect(done).toBe(true);
  });
});
