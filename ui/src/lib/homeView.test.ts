import { flushSync, mount, unmount } from 'svelte';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import HomeView from '../components/HomeView.svelte';
import type { DaemonDocument } from './daemonApi';

const followed = vi.hoisted(() => ({
  onChange: (_: DaemonDocument[]) => {}, onIncompatible: () => {}, onProblem: () => {},
}));
vi.mock('./daemonApi', () => ({ getCapabilities: async () => ({ localDocuments: true, backgroundSync: true }) }));
vi.mock('./liveDocuments', async original => ({
  ...await original<object>(),
  followDocuments: (onChange: typeof followed.onChange, onIncompatible: () => void, onProblem: () => void) => {
    Object.assign(followed, { onChange, onIncompatible, onProblem });
    return () => {};
  },
}));

const docOf = (id: string) => ({
  id, path: `/n/${id}.md`, displayPath: `~/${id}.md`, title: id, state: 'ACTIVE', excluded: false, upload: 'ALLOWED',
  remoteUrl: 'https://vso.example', syncState: 'CONFLICT', syncMessage: `run \`verso merge ${id}.md 0123456789ab\``, shellPath: `/n/${id}.md`, matchesRemote: false, syncing: false, syncError: null,
  unresolvedCommentCount: 2, pendingSuggestionCount: null, lastUsedAt: null, lastActivityAt: null,
}) as DaemonDocument;

let app: object;
beforeEach(async () => {
  app = mount(HomeView, { target: document.body, props: { local: true } });
  flushSync();
  await new Promise(r => setTimeout(r));
});
afterEach(() => unmount(app));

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
