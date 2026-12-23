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

// The server: `head` is committed, and the text has an uncommitted copy until it isn't 'old'.
let head: string;
let sent: Anchor[];
let app: object;
const onClose = vi.fn();

beforeEach(() => {
  head = 'old';
  sent = [];
  vi.spyOn(console, 'error').mockImplementation(() => {});
  vi.stubGlobal('fetch', vi.fn(async (_: string, init: RequestInit) => {
    const { anchor, from_rev } = JSON.parse(init.body as string);
    sent.push(anchor);
    const reply = (body: object, status: number) => new Response(JSON.stringify(body), { status });
    if (from_rev !== head) return reply({ error: 'stale_revision', head }, 409);
    if (head === 'old') return reply({ error: refusal, code: 'UNCOMMITTED_COPY' }, 409);
    return reply({ id: 's1', anchor }, 201);
  }));
  doc.set(docAt('old'));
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
  await send('.tooltip-submit');
  expect(error()).toContain(refusal);
  expect(draft()).toBe('20');
  expect(onClose).not.toHaveBeenCalled();
  head = 'new';
  doc.set(docAt('new'));
  await send('.tooltip-retry');
  expect(onClose).toHaveBeenCalled();
  expect(sent.map(a => [a.rev, a.start])).toEqual([['old', at], ['new', at]]);
});

it('can still send it if the page got the commit late', async () => {
  await send('.tooltip-submit');
  head = 'new';
  await send('.tooltip-retry');
  expect(error()).toContain('still loading the commit');
  expect(draft()).toBe('20');
  doc.set(docAt('new'));
  await send('.tooltip-retry');
  expect(onClose).toHaveBeenCalled();
});

it('asks to select the text again if other text was committed', async () => {
  await send('.tooltip-submit');
  head = 'new';
  doc.set(docAt('new', `New.\n\n${text}`));
  await send('.tooltip-retry');
  expect(error()).toContain('select the text again');
  expect(document.querySelector('.tooltip-retry')).toBeNull();
  expect(sent.at(-1)!.rev).toBe('old');
});

it('can still send it if the server was unreachable in between', async () => {
  await send('.tooltip-submit');
  vi.mocked(fetch).mockRejectedValueOnce(new TypeError('Failed to fetch'));
  await send('.tooltip-retry');
  expect(error()).toContain('Could not reach the server');
  head = 'new';
  doc.set(docAt('new'));
  await send('.tooltip-retry');
  expect(onClose).toHaveBeenCalled();
});
