import { afterEach, beforeAll, expect, it, vi } from 'vitest';

const HTML = '<!doctype html><title>verso</title><div id="app"></div>';

const WAIT = { timeout: 4000 };

let close: (() => Promise<void>) | undefined;

/** Show the page at `path` with `fetch` answering every request with `reply`. */
async function openPage(path: string, reply: () => Promise<Response>) {
  vi.resetModules();
  vi.spyOn(console, 'error').mockImplementation(() => {});
  vi.stubGlobal('fetch', vi.fn(reply));
  vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
  window.history.replaceState(null, '', path);
  const { default: App } = await import('../App.svelte');
  // Imported here so it is the same copy of Svelte the reset App uses.
  const { mount, unmount } = await import('svelte');
  const app = mount(App, { target: document.body });
  close = () => unmount(app);
}

// Compiling the whole app can take longer than a test's time limit.
beforeAll(async () => {
  vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
  await import('../App.svelte');
}, 60_000);

afterEach(async () => {
  await close?.();
  close = undefined;
  document.body.innerHTML = '';
  window.history.replaceState(null, '', '/');
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

const html = async () => new Response(HTML, { headers: { 'content-type': 'text/html' } });
const unreachable = async () => { throw new TypeError('Failed to fetch'); };

it.each(['/', '/d/Ab3xYz09QrSt', '/home'])('says the versions may differ when %s gets HTML', async path => {
  await openPage(path, html);
  await vi.waitFor(() => expect(document.body.textContent).toContain('may be from different versions'), WAIT);
  expect(document.body.textContent).not.toContain("Can't reach");
});

it.each(['/d/Ab3xYz09QrSt', '/home'])("says the server can't be reached when %s gets no answer", async path => {
  await openPage(path, unreachable);
  await vi.waitFor(() => expect(document.body.textContent).toContain("Can't reach the"), WAIT);
  expect(document.body.textContent).not.toContain('different versions');
});
