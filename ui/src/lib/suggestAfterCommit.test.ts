import { flushSync, mount, unmount } from 'svelte';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import CommentTooltip from '../components/CommentTooltip.svelte';
import { doc } from './stores';
import type { Anchor, Doc } from './types';

const text = 'Cost: 10.\n\nCost: 10.\n';
const at = text.lastIndexOf('10');
const refusal = 'This text has an uncommitted copy. Commit first, then suggest again.';
const docAt = (head: string, content = text) =>
  ({ content, head, filename: 'a.md', title: 'a', author: { id: 'ann', name: 'Ann', email: 'ann@example.com' } }) as Doc;

// The server. The text has an uncommitted copy while `head` is in `copied`.
let head: string;
let file: string;
let texts: Record<string, string>;
let copied: string[];
let sent: Anchor[];
let app: object;
const onClose = vi.fn();

/** Commit `committed` as `rev`. The page isn't told. */
function commit(rev: string, committed = text) {
  head = rev;
  file = texts[rev] = committed;
}

function open(shown: string) {
  doc.set(docAt('old', shown));
  file = shown;
  const at = shown.lastIndexOf('10');
  app = mount(CommentTooltip, {
    target: document.body,
    props: { x: 0, y: 0, selectedText: '10', sourceStart: at, sourceEnd: at + 2, renderedContext: '', selectionOffset: 0, onClose },
  });
  flushSync();
  click('.tooltip-suggest-btn');
  const input = document.querySelector('textarea')!;
  input.value = '20';
  input.dispatchEvent(new Event('input', { bubbles: true }));
  flushSync();
}

beforeEach(() => {
  head = 'old';
  texts = { old: 'Cost: 10.\n' };
  copied = ['old'];
  sent = [];
  vi.spyOn(console, 'error').mockImplementation(() => {});
  vi.stubGlobal('fetch', vi.fn(async (url: string, init?: RequestInit) => {
    const reply = (body: object, status = 200) => new Response(JSON.stringify(body), { status });
    if (url.endsWith('/api/doc')) return reply(docAt(head, file));
    const rev = /\/api\/revisions\/(.+)$/.exec(url)?.[1];
    if (rev) return reply({ rev_id: rev, content: texts[rev] });
    const { anchor, from_rev } = JSON.parse(init!.body as string);
    sent.push(anchor);
    if (from_rev !== head) return reply({ error: 'stale_revision', head }, 409);
    if (copied.includes(head)) return reply({ error: refusal, code: 'UNCOMMITTED_COPY' }, 409);
    return reply({ id: 's1', anchor }, 201);
  }));
});
afterEach(() => {
  unmount(app);
  doc.set(null);
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  onClose.mockClear();
});

function click(selector: string) {
  document.querySelector<HTMLButtonElement>(selector)!.click();
  flushSync();
}
async function send(selector: string) {
  click(selector);
  await vi.waitFor(() => { flushSync(); expect(document.querySelector('.tooltip-submit')!.textContent).toBe('Suggest'); });
  await new Promise(r => setTimeout(r));
  flushSync();
}
const error = () => document.querySelector('.tooltip-error')?.textContent;
const draft = () => document.querySelector('textarea')!.value;

it('sends the kept draft on the new revision after a commit', async () => {
  open(text);
  await send('.tooltip-submit');
  expect(error()).toContain(refusal);
  expect(draft()).toBe('20');
  expect(onClose).not.toHaveBeenCalled();
  await send('.tooltip-retry');
  expect(error()).toContain(refusal);
  // The page isn't told of the commit, as when the file can't be watched.
  commit('new');
  await send('.tooltip-retry');
  expect(onClose).toHaveBeenCalled();
  expect(sent.map(a => [a.rev, a.start])).toEqual([['old', at], ['old', at], ['new', at]]);
});

it('can still send it if the file was edited again after the commit', async () => {
  open(text);
  await send('.tooltip-submit');
  commit('new');
  file = `New.\n\n${text}`;
  doc.set(docAt('new', file));
  await send('.tooltip-retry');
  expect(onClose).toHaveBeenCalled();
  expect([sent.at(-1)!.rev, sent.at(-1)!.start]).toEqual(['new', at]);
});

it('keeps the anchor on the text through a second refusal and commit', async () => {
  copied = ['old', 'new'];
  open(text.replace(/\n/g, '\r\n'));
  await send('.tooltip-submit');
  commit('new');
  await send('.tooltip-retry');
  expect(error()).toContain(refusal);
  commit('newer');
  await send('.tooltip-retry');
  expect(onClose).toHaveBeenCalled();
  expect(sent.map(a => [a.rev, a.start, a.exact])).toEqual([['old', at + 2, '10'], ['new', at, '10'], ['newer', at, '10']]);
});

it('can still send it if the commit comes while it is being sent', async () => {
  open(text);
  await send('.tooltip-submit');
  const answer = vi.mocked(fetch).getMockImplementation()!;
  vi.mocked(fetch).mockImplementationOnce(async (...args) => {
    const before = await answer(...args);
    commit('new');
    return before;
  });
  await send('.tooltip-retry');
  expect(error()).toContain('committed just now');
  expect(draft()).toBe('20');
  await send('.tooltip-retry');
  expect(onClose).toHaveBeenCalled();
});

it('asks to select the text again if other text was committed', async () => {
  open(text);
  await send('.tooltip-submit');
  commit('new', `New.\n\n${text}`);
  await send('.tooltip-retry');
  expect(error()).toContain('select the text again');
  expect(document.querySelector('.tooltip-retry')).toBeNull();
  expect(sent.at(-1)!.rev).toBe('old');
});

it('can still send it if the server was unreachable in between', async () => {
  open(text);
  await send('.tooltip-submit');
  vi.mocked(fetch).mockRejectedValueOnce(new TypeError('Failed to fetch'));
  await send('.tooltip-retry');
  expect(error()).toContain('Could not reach the server');
  commit('new');
  await send('.tooltip-retry');
  expect(onClose).toHaveBeenCalled();
});
