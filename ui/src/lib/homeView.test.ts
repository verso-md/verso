import { flushSync, mount, unmount } from 'svelte';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import HomeView from '../components/HomeView.svelte';
import type { DaemonDocument, OpenItem } from './daemonApi';

const followed = vi.hoisted(() => ({
  onChange: (_: DaemonDocument[]) => {}, onIncompatible: () => {}, onProblem: () => {}, onOpenItems: (_: OpenItem[]) => {},
  onOpenItemsProblem: () => {},
}));
const daemon = vi.hoisted(() => ({
  capabilities: { localDocuments: true, backgroundSync: true, documentControls: true },
  setDocumentPinned: vi.fn(async () => {}), setDocumentArchived: vi.fn(async () => {}), setSyncPaused: vi.fn(async () => {}),
  relocateDocument: vi.fn(async (_: string, _path: string) => {}), forgetDocument: vi.fn(async () => {}),
}));
vi.mock('./daemonApi', () => ({ MAX_OPEN_ITEMS: 50, getCapabilities: async () => daemon.capabilities, ...daemon }));
vi.mock('./liveDocuments', async original => ({
  ...await original<object>(),
  followDocuments: (onChange: typeof followed.onChange, onIncompatible: () => void, onProblem: () => void, onOpenItems: typeof followed.onOpenItems, onOpenItemsProblem: () => void) => {
    Object.assign(followed, { onChange, onIncompatible, onProblem, onOpenItems, onOpenItemsProblem });
    return () => {};
  },
}));

const docOf = (id: string, over: Partial<DaemonDocument> = {}) => ({
  id, path: `/n/${id}.md`, displayPath: `~/${id}.md`, title: id, state: 'ACTIVE', excluded: false, pinned: false, pinnedByConfig: false, archived: false, upload: 'ALLOWED',
  remoteUrl: 'https://vso.example', syncState: 'CONFLICT', syncMessage: `run \`verso merge ${id}.md 0123456789ab\``, shellPath: `/n/${id}.md`, matchesRemote: false, syncing: false, syncError: null,
  unresolvedCommentCount: 2, pendingSuggestionCount: null, lastUsedAt: null, lastActivityAt: null, ...over,
}) as DaemonDocument;

let app: object;
const settle = async () => { await new Promise(r => setTimeout(r)); flushSync(); };
async function start() {
  app = mount(HomeView, { target: document.body, props: { local: true } });
  flushSync();
  await settle();
}
beforeEach(start);
afterEach(() => {
  unmount(app);
  window.location.hash = '';
  vi.clearAllMocks();
});

const text = () => { flushSync(); return document.body.textContent; };

it('shows an empty list, as `/` might lead back here', () => {
  followed.onChange([]);
  expect(text()).toContain('No documents yet');
});

it('says so while the first list cannot be fetched, but keeps one it has', () => {
  followed.onProblem();
  expect(text()).toContain("Can't reach");
  followed.onChange([docOf('a'), docOf('b')]);
  expect(text()).not.toContain("Can't reach");
  followed.onProblem();
  expect(text()).toContain('~/a.md');
  followed.onIncompatible();
  expect(text()).toContain('different versions');
});

it('shows the counts, the status and what to do about it', () => {
  followed.onChange([docOf('a'), docOf('b')]);
  expect(text()).toContain('2 comments');
  const link = document.querySelector('.doc-link')!;
  expect(link.getAttribute('href')).toBe('/d/a');
  expect(document.getElementById(link.getAttribute('aria-describedby')!)!.textContent).toContain('verso merge a.md 0123456789ab');
});

const button = (name: string) => {
  const found = [...document.querySelectorAll('button')].find(b => b.textContent === name);
  if (!found) throw new Error(`no button ${name} in ${text()}`);
  return found;
};
const labels = () => { flushSync(); return [...document.querySelectorAll('.controls button')].map(b => b.textContent); };
const more = (i = 0) => document.querySelectorAll<HTMLButtonElement>('button.more')[i].click();
const go = async (hash: string) => { window.location.hash = hash; await settle(); };

it('has archived and missing documents in lists of their own', async () => {
  followed.onChange([docOf('a'), docOf('put-away', { state: 'ARCHIVED', archived: true }), docOf('moved', { state: 'MISSING' })]);
  followed.onOpenItems([]);
  expect(text()).toMatch(/documents 1\s*to review 0\s*archived 1\s*not found 1/);
  expect(text()).not.toContain('~/put-away.md');
  await go('archived');
  expect(text()).toContain('~/put-away.md');
  expect(text()).not.toContain('~/a.md');
  await go('missing');
  expect(text()).toContain('~/moved.md');
  expect(document.querySelector('a.doc-link'), 'nothing to open').toBeNull();
  expect(labels()).toEqual(['Relocate…', 'Archive', 'Forget…']);
});

it.each([
  ['shown', {}, 'documents 1'],
  ['one to bring back', { state: 'ARCHIVED', archived: true }, 'archived 1'],
] as const)('stays when the only document is %s', (_, over, count) => {
  followed.onChange([docOf('only', over)]);
  expect(text()).toContain(count);
  expect(text()).not.toContain('No documents yet');
});

it('offers what makes sense for a document', async () => {
  followed.onChange([docOf('a'), docOf('local', { remoteUrl: null }), docOf('b', { pinned: true, excluded: true, state: 'EXCLUDED' })]);
  expect(labels()).toEqual([]);
  flushSync(() => more());
  expect(labels()).toEqual(['Pin', 'Pause sync', 'Archive', 'Forget…']);
  button('Pin').click();
  await settle();
  expect(daemon.setDocumentPinned).toHaveBeenCalledWith('a', true);
  flushSync(() => more(1));
  expect(labels()).toEqual(['Archive', 'Forget…']);
  flushSync(() => more(2));
  expect(labels()).toEqual(['Unpin', 'Resume sync', 'Archive', 'Forget…']);
  button('Resume sync').click();
  await settle();
  expect(daemon.setSyncPaused).toHaveBeenCalledWith('b', false);
});

it('says that the config pins a document, and does not offer to unpin it', () => {
  followed.onChange([docOf('a', { pinnedByConfig: true }), docOf('b', { pinned: true, pinnedByConfig: true }), docOf('c', { pinned: true })]);
  flushSync();
  const facts = [...document.querySelectorAll('.facts')].map(f => f.textContent);
  expect(facts.map(f => f!.match(/pinned( by config)?/)?.[0])).toEqual(['pinned by config', 'pinned by config', 'pinned']);
  for (const i of [0, 1]) {
    flushSync(() => more(i));
    expect(labels()).toEqual(['Pause sync', 'Archive', 'Forget…']);
    const note = document.querySelector('.controls')!.textContent;
    expect(note).toContain('[daemon] pinned');
    // Taking it out of the config isn't enough then.
    expect(note!.includes('pinned here too')).toBe(i === 1);
  }
  // As soon as the config doesn't any more.
  followed.onChange([docOf('a'), docOf('b', { pinned: true })]);
  expect(labels()).toEqual(['Unpin', 'Pause sync', 'Archive', 'Forget…']);
  expect(document.querySelector('.controls')!.textContent).not.toContain('[daemon] pinned');
});

it('does not say that a pinned document without a remote is synced', () => {
  followed.onChange([docOf('a', { pinnedByConfig: true, remoteUrl: null }), docOf('b', { pinned: true, remoteUrl: null })]);
  flushSync();
  const tags = [...document.querySelectorAll('.facts [title]')].filter(t => t.textContent!.startsWith('pinned'));
  expect(tags.map(t => t.textContent)).toEqual(['pinned by config', 'pinned']);
  for (const tag of tags) expect(tag.getAttribute('title')).toMatch(/^Whenever it can sync/);
  expect(tags[0].getAttribute('title')).toContain('[daemon] pinned');
});

it('forgets a document only once that is confirmed', async () => {
  followed.onChange([docOf('a'), docOf('b')]);
  flushSync();
  flushSync(() => more());
  button('Forget…').click();
  await settle();
  expect(text()).toContain('stay on disk');
  expect(document.activeElement?.textContent).toBe('Cancel');
  button('Cancel').click();
  await settle();
  expect(document.activeElement?.textContent).toBe('Forget…');
  expect(daemon.forgetDocument).not.toHaveBeenCalled();
  button('Forget…').click();
  await settle();
  button('Forget').click();
  await settle();
  expect(daemon.forgetDocument).toHaveBeenCalledWith('a');
});

it('says why a document cannot be relocated, and keeps the path', async () => {
  await go('missing');
  followed.onChange([docOf('moved', { state: 'MISSING' })]);
  flushSync();
  button('Relocate…').click();
  await settle();
  const input = document.querySelector('input')!;
  expect(input.value).toBe('~/moved.md');
  input.value = ' ~/new.md ';
  input.dispatchEvent(new Event('input'));
  daemon.relocateDocument.mockRejectedValueOnce(new Error("can't confirm\n  hint: run `verso daemon relocate a b`"));
  button('Relocate').click();
  await settle();
  expect(daemon.relocateDocument).toHaveBeenCalledWith('moved', '~/new.md');
  expect(document.querySelector('[role=alert]')!.textContent).toBe("can't confirm\n  hint: run `verso daemon relocate a b`");
  expect(document.querySelector('input')!.value).toBe(' ~/new.md ');
});

it('lists what is open, linked to its place', async () => {
  await go('review');
  followed.onChange([docOf('a'), docOf('b')]);
  const item = { documentId: 'a', documentTitle: 'Plan', author: 'Ann', createdAt: new Date().toISOString() };
  followed.onOpenItems([
    { ...item, __typename: 'CommentActivity', id: 'c1', snippet: 'Why?', isReply: false },
    { ...item, __typename: 'SuggestionActivity', id: 's1', snippet: '' },
  ]);
  expect(text()).toContain('to review 2');
  const links = [...document.querySelectorAll('a.item')];
  expect(links.map(l => l.getAttribute('href'))).toEqual(['/d/a#comment=c1', '/d/a#suggestion=s1']);
  expect(links[0].textContent).toMatch(/Why\?.*Ann commented in Plan.*just now/s);
  expect(links[1].textContent).toContain('(delete text)');
  followed.onOpenItems([]);
  expect(text()).toContain('No unresolved comments');
});

it('says so while the review list cannot be fetched, but keeps one it has', async () => {
  await go('review');
  followed.onChange([docOf('a')]);
  expect(text()).toContain('Loading…');
  followed.onOpenItemsProblem();
  expect(text()).toContain("Can't load the comments");
  followed.onOpenItems([]);
  expect(text()).toContain('No unresolved comments');
  followed.onOpenItemsProblem();
  expect(text()).toContain('No unresolved comments');
  expect(text()).not.toContain("Can't load");
});

it('says where the documents are when all are in other lists', () => {
  followed.onChange([docOf('put-away', { state: 'ARCHIVED', archived: true })]);
  expect(text()).toContain('All your documents are archived or not found');
});

it('has no controls where the server does not support them', async () => {
  unmount(app);
  daemon.capabilities.documentControls = false;
  await start();
  followed.onChange([docOf('a'), docOf('b')]);
  expect(text()).toContain('~/a.md');
  expect(document.querySelector('button.more')).toBeNull();
  daemon.capabilities.documentControls = true;
});
