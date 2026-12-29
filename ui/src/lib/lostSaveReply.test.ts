import { EditorView } from '@codemirror/view';
import { flushSync, mount, unmount } from 'svelte';
import { get } from 'svelte/store';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import SourceEditor from '../components/SourceEditor.svelte';
import TopBar from '../components/TopBar.svelte';
import { connectionStatus, contributorIdentity, doc, editMode, editorBaseRev, editorUnconfirmedSave, isDirty, savingContent } from './stores';
import type { Doc } from './types';

interface Save { content: string; base_rev: string; base_content: string; message?: string; author_name: string; author_email?: string }
interface Rev extends Save { id: string; parents: string[]; text: string }

const BASE = 'Plan.\n';
const FIRST = 'Plan.\n\nWe ship today.\n';
const SECOND = 'Plan.\n\nWe ship on Friday, after the review.\n';

// The server. A save on an older revision is merged by keeping the paragraphs both sides
// added, unless the same save is already in the history.
let revs: Rev[];
let sent: Save[];
/** What happens to each save in turn: answered (the default), its reply lost, or never received. */
let network: ('reply lost' | 'not received' | Response)[];
let lookupFails: boolean;
/** A save of this text never gets an answer, and isn't made. */
let cutOff: string | null;
/** Saves are answered once this is done. */
let held: Promise<void> | null;
let apps: object[];

const head = () => revs.at(-1)!;
const paragraphs = (t: string) => t.trim().split('\n\n');
const reply = (body: object, status = 200) => new Response(JSON.stringify(body), { status });

function commit(save: Partial<Save>, parents: string[], text: string) {
  const id = `r${revs.length}`;
  revs.push({ content: text, base_rev: '', base_content: '', author_name: 'x', ...save, id, parents, text });
  return id;
}

function answer(save: Save): Response {
  const made = revs.find(r => r.parents.length === 1 && r.parents[0] === save.base_rev
    && r.text === save.content && r.message === save.message && r.author_name === save.author_name);
  if (made && save.base_rev !== head().id) return reply({ rev_id: head().id, content: head().text, merge: null, client_rev: made.id });
  if (save.content === head().text) return reply({ error: 'no changes' }, 400);
  if (save.base_rev === head().id) {
    return reply({ rev_id: commit(save, [save.base_rev], save.content), content: save.content, merge: null, client_rev: null });
  }
  const base = paragraphs(revs.find(r => r.id === save.base_rev)!.text);
  const [ours, theirs] = [paragraphs(save.content), paragraphs(head().text)];
  const kept = theirs.filter(p => !base.includes(p) || ours.includes(p));
  const text = `${[...kept, ...ours.filter(p => !base.includes(p) && !kept.includes(p))].join('\n\n')}\n`;
  const other = head().id;
  const client_rev = commit(save, [save.base_rev], save.content);
  const rev_id = commit({}, [other, client_rev], text);
  return reply({ rev_id, content: text, merge: { merged: true, client_rev, lww: 0, lww_loser: null }, client_rev });
}

function open(component: typeof TopBar | typeof SourceEditor) {
  const app = mount(component, { target: document.body });
  apps.push(app);
  flushSync();
  return app;
}

beforeEach(() => {
  revs = [];
  commit({}, [], BASE);
  sent = [];
  network = [];
  apps = [];
  lookupFails = false;
  cutOff = null;
  held = null;
  vi.spyOn(console, 'error').mockImplementation(() => {});
  vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
  vi.stubGlobal('ResizeObserver', class { observe() {} disconnect() {} });
  vi.stubGlobal('fetch', vi.fn(async (url: string, init?: RequestInit) => {
    const rev = /\/api\/revisions\/(.+)$/.exec(url)?.[1];
    if (rev) return reply({ rev_id: rev, content: revs.find(r => r.id === rev)!.text });
    if (url.endsWith('/api/revisions')) return lookupFails ? reply({}, 500) : reply(revs.map(r => (
      { rev_id: r.id, parents: r.parents, message: r.message ?? 'edit', contributor: r.author_name }
    )));
    if (url.endsWith('/api/contributors')) return reply(['Ann', 'Bob'].map(name => ({ id: name, name, email: `${name.toLowerCase()}@example.com` })));
    if (init?.method !== 'POST') return reply(url.endsWith('/api/doc') ? { content: head().text, head: head().id } : []);
    const save = JSON.parse(init.body as string) as Save;
    sent.push(save);
    await held;
    const fate = save.content === cutOff ? 'not received' : network.shift();
    if (fate instanceof Response) return fate;
    if (fate === 'not received') throw new TypeError('Failed to fetch');
    const res = answer(save);
    if (fate === 'reply lost') throw new TypeError('Failed to fetch');
    return res;
  }));
  localStorage.clear();
  connectionStatus.set('connected');
  contributorIdentity.set({ name: 'Ann', email: 'ann@example.com' });
  doc.set({ content: BASE, head: 'r0', filename: 'a.md', title: 'a' } as Doc);
  editMode.set(true);
  open(TopBar);
  open(SourceEditor);
});
afterEach(async () => {
  for (const app of apps) await unmount(app);
  document.body.innerHTML = '';
  editMode.set(false);
  doc.set(null);
  contributorIdentity.set(null);
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function type(text: string) {
  const view = EditorView.findFromDOM(document.querySelector('.cm-editor')!)!;
  view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: text } });
  flushSync();
}
const settled = () => vi.waitFor(() => {
  flushSync();
  expect(document.querySelector('.save-wrapper .error-popover') !== null || get(editorUnconfirmedSave) === null).toBe(true);
});
/** Save without a message, as when the editor loses focus. */
async function save() {
  window.dispatchEvent(new CustomEvent('verso:save-request', { detail: { auto: true } }));
  await settled();
}
async function retry() {
  const button = [...document.querySelectorAll<HTMLButtonElement>('.save-wrapper .error-popover button')].find(b => b.textContent!.trim() === 'Retry');
  button!.click();
  await settled();
}

it.each([['Save', save], ['Retry', retry]])('leaves only the changed text after a lost reply (%s)', async (_, again) => {
  network = ['reply lost'];
  type(FIRST);
  await save();
  type(SECOND);
  await again();
  expect(head().text).toBe(SECOND);
  expect(sent[1]).toEqual(sent[0]);
  expect(sent[2]).toMatchObject({ content: SECOND, base_rev: 'r1', base_content: FIRST });
  expect(get(editorBaseRev)).toBe('r2');
});

it('leaves only the changed text when saving by itself after a reconnect', async () => {
  network = ['reply lost'];
  type(FIRST);
  vi.spyOn(navigator, 'onLine', 'get').mockReturnValue(false);
  await save();
  type(SECOND);
  vi.spyOn(navigator, 'onLine', 'get').mockReturnValue(true);
  window.dispatchEvent(new Event('online'));
  await settled();
  expect(sent).toHaveLength(3);
  expect(head().text).toBe(SECOND);
});

it('has the same result if the first save was never received', async () => {
  network = ['not received'];
  type(FIRST);
  await save();
  type(SECOND);
  await save();
  expect(head().text).toBe(SECOND);
});

it.each(['reply lost', 'not received'] as const)('keeps what others added meanwhile (%s)', async fate => {
  network = [fate];
  type(FIRST);
  await save();
  commit({}, [head().id], `Preface.\n\n${head().text}`);
  type(SECOND);
  await save();
  expect(paragraphs(head().text).sort()).toEqual(['Plan.', 'Preface.', 'We ship on Friday, after the review.']);
});

it('still knows of the save after its reply is lost twice', async () => {
  network = ['reply lost', 'reply lost'];
  type(FIRST);
  await save();
  type(SECOND);
  lookupFails = true;
  await save();
  expect(sent).toHaveLength(2);
  lookupFails = false;
  await save();
  expect(head().text).toBe(SECOND);
});

it('finds the first save itself if the second reply is lost too', async () => {
  network = ['reply lost', 'reply lost'];
  type(FIRST);
  await save();
  type(SECOND);
  await save();
  expect(sent.at(-1)).toMatchObject({ content: SECOND, base_rev: 'r1' });
  expect(head().text).toBe(SECOND);
});

it('gives up on a save that never gets an answer, and saves the newer text', async () => {
  cutOff = FIRST;
  type(FIRST);
  await save();
  type(SECOND);
  // While the server can't be reached at all, nothing is known about the save.
  lookupFails = true;
  await save();
  await save();
  lookupFails = false;
  // It may still be on its way.
  await save();
  expect(sent.map(s => s.content)).toEqual([FIRST, FIRST, FIRST, FIRST]);
  await save();
  expect(sent.at(-1)).toMatchObject({ content: SECOND, base_rev: 'r0', base_content: BASE });
  expect(head().text).toBe(SECOND);
});

it('keeps the save after "no changes" until it knows which revision has the text', async () => {
  network = ['reply lost', reply({ error: 'no changes' }, 400), reply({ error: 'no changes' }, 400)];
  type(FIRST);
  await save();
  type(SECOND);
  lookupFails = true;
  await save();
  expect(sent).toHaveLength(2);
  lookupFails = false;
  await save();
  expect(sent.at(-1)).toMatchObject({ content: SECOND, base_rev: 'r1', base_content: FIRST });
  expect(head().text).toBe(SECOND);
});

// As the hosted server does for a save it already has.
it('finds the revision after "no changes" when others saved since', async () => {
  network = ['reply lost', reply({ error: 'no changes' }, 400)];
  type(FIRST);
  await save();
  commit({}, ['r1'], `Preface.\n\n${FIRST}`);
  type(SECOND);
  await save();
  expect(sent.at(-1)).toMatchObject({ content: SECOND, base_rev: 'r1' });
  expect(paragraphs(head().text).sort()).toEqual(['Plan.', 'Preface.', 'We ship on Friday, after the review.']);
});

it('goes on from the first save if sending the newer text fails', async () => {
  network = ['reply lost', reply({ rev_id: 'r1', content: FIRST, merge: null, client_rev: 'r1' }), 'reply lost'];
  type(FIRST);
  await save();
  type(SECOND);
  await save();
  type('Plan.\n\nThird.\n');
  await save();
  expect(head().text).toBe('Plan.\n\nThird.\n');
});

it('sends unchanged text once', async () => {
  network = ['reply lost'];
  type(FIRST);
  await save();
  await save();
  expect(sent).toHaveLength(2);
  expect(revs).toHaveLength(2);
});

it('still knows of the save after the editor is closed and opened', async () => {
  network = ['reply lost'];
  type(FIRST);
  await save();
  type(SECOND);
  await unmount(apps.pop()!);
  open(SourceEditor);
  await save();
  expect(head().text).toBe(SECOND);
});

it('sends a save the server refused only once', async () => {
  network = [reply({ error: 'bad' }, 400)];
  type(FIRST);
  await save();
  type(SECOND);
  await save();
  expect(sent.map(s => s.content)).toEqual([FIRST, SECOND]);
});

it('saves the newer text if the server refuses the first one when it is sent again', async () => {
  network = ['not received', reply({ error: 'failed to read asset: a.png' }, 500)];
  type(FIRST);
  await save();
  type(SECOND);
  await save();
  expect(sent.map(s => s.content)).toEqual([FIRST, FIRST, SECOND]);
  expect(head().text).toBe(SECOND);
});

it.each([
  ['fails', { error: 'timed out waiting for the store lock' }, 500],
  ['refuses its size', { error: 'too large', code: 'DOCUMENT_FULL' }, 413],
])('finds the first save itself if the server %s when it is sent again', async (_, body, status) => {
  network = ['reply lost', reply(body, status)];
  type(FIRST);
  await save();
  type(SECOND);
  await save();
  expect(sent.at(-1)).toMatchObject({ content: SECOND, base_rev: 'r1' });
  expect(head().text).toBe(SECOND);
});

it('keeps the save while it cannot find out whether it was made', async () => {
  network = ['reply lost', reply({ error: 'broken config' }, 500)];
  type(FIRST);
  await save();
  type(SECOND);
  lookupFails = true;
  await save();
  expect(sent).toHaveLength(2);
  lookupFails = false;
  await save();
  expect(head().text).toBe(SECOND);
});

it('goes on as the new author if the configured one changed', async () => {
  const author = { id: 'bo', name: 'Bo', email: 'bo@example.com', source: 'git', source_name: 'git config', document_config: 'c' };
  const changed = () => reply({ error: 'x', code: 'AUTHOR_CHANGED', author }, 409);
  network = ['reply lost', changed(), changed()];
  type(FIRST);
  await save();
  type(SECOND);
  await save();
  await save();
  expect(sent.at(-1)).toMatchObject({ content: SECOND, base_rev: 'r1', author_name: 'Bo' });
  expect(head().text).toBe(SECOND);
});

it('saves the newer text on the first after the editor closed while saving', async () => {
  network = ['reply lost'];
  type(FIRST);
  window.dispatchEvent(new CustomEvent('verso:save-request', { detail: { auto: true } }));
  type(SECOND);
  await unmount(apps.pop()!);
  await vi.waitFor(() => expect(revs).toHaveLength(2));
  await new Promise(r => setTimeout(r));
  open(SourceEditor);
  await save();
  expect(head().text).toBe(SECOND);
});

/** Start a save, do `meanwhile` before it is answered, and wait for the end. */
async function saveAnd(meanwhile: () => void | Promise<void>) {
  let release!: () => void;
  held = new Promise(r => { release = r; });
  window.dispatchEvent(new CustomEvent('verso:save-request', { detail: { auto: true } }));
  flushSync();
  await meanwhile();
  release();
  await vi.waitFor(() => expect(get(savingContent)).toBeNull());
  flushSync();
}

it('can save the old text again after a lost reply', async () => {
  network = ['reply lost'];
  type(FIRST);
  await save();
  type(BASE);
  expect(get(isDirty)).toBe(true);
  await save();
  expect(head().text).toBe(BASE);
  expect(get(isDirty)).toBe(false);
});

it('keeps text put back while a newer one is saved, also if the editor closes', async () => {
  network = ['reply lost'];
  type(FIRST);
  await save();
  type(SECOND);
  await saveAnd(async () => {
    type(FIRST);
    await unmount(apps.pop()!);
  });
  expect(head().text).toBe(SECOND);
  open(SourceEditor);
  expect(get(isDirty)).toBe(true);
  await save();
  expect(head().text).toBe(FIRST);
});

it.each([['once', 1], ['twice', 2]])('goes on in an editor reopened %s while saving', async (_, times) => {
  network = ['reply lost'];
  type(FIRST);
  await save();
  type(SECOND);
  await saveAnd(async () => {
    for (let i = 0; i < times; i++) {
      await unmount(apps.pop()!);
      open(SourceEditor);
    }
    type('Plan.\n\nThird.\n');
  });
  expect(get(editorBaseRev)).toBe('r2');
  await save();
  expect(head().text).toBe('Plan.\n\nThird.\n');
});

it('moves on the draft of an editor that was reopened and closed while saving', async () => {
  network = ['reply lost'];
  type(FIRST);
  await save();
  type(SECOND);
  await saveAnd(async () => {
    await unmount(apps.pop()!);
    open(SourceEditor);
    type('Plan.\n\nThird.\n');
    await unmount(apps.pop()!);
  });
  open(SourceEditor);
  expect(get(editorBaseRev)).toBe('r2');
  await save();
  expect(head().text).toBe('Plan.\n\nThird.\n');
});

it('uses the revision it found for text typed during the retry', async () => {
  network = ['reply lost', reply({ error: 'timed out' }, 500)];
  type(FIRST);
  await save();
  await saveAnd(() => type(SECOND));
  expect(sent).toHaveLength(2);
  expect(get(editorBaseRev)).toBe('r1');
  await save();
  expect(head().text).toBe(SECOND);
});

it.each([{ author_name: 'Bob' }, { author_name: 'Ann', message: 'other' }])('does not take another save of the same text for its own (%o)', async other => {
  network = ['not received', reply({ error: 'timed out' }, 500)];
  type(FIRST);
  await save();
  commit(other, ['r0'], FIRST);
  type(SECOND);
  await save();
  expect(sent.at(-1)).toMatchObject({ content: SECOND, base_rev: 'r0' });
  expect(paragraphs(head().text)).toContain('We ship today.');
});

it('keeps the save if the server may have stored it as other text', async () => {
  await unmount(apps.pop()!);
  doc.set({ content: 'Plan.\n\nOn disk.\n', head: 'r0', filename: 'a.md', title: 'a' } as Doc);
  open(SourceEditor);
  network = ['not received', reply({ error: 'timed out' }, 500), reply({ rev_id: 'r1', content: 'x', merge: null, client_rev: 'r1' })];
  type('Plan.\n\nOn disk.\n\nWe ship today.\n');
  await save();
  commit({ author_name: 'Ann' }, ['r0'], FIRST);
  type('Plan.\n\nOn disk.\n\nWe ship on Friday.\n');
  await save();
  expect(sent).toHaveLength(2);
  await save();
  expect(sent.at(-1)).toMatchObject({ base_rev: 'r1', base_content: 'Plan.\n\nOn disk.\n\nWe ship today.\n' });
});
