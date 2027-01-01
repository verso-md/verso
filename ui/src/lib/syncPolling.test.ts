import { afterEach, beforeAll, beforeEach, expect, it, vi } from 'vitest';

let close: (() => Promise<void>) | undefined;
let status: Record<string, unknown>;
let polls = 0;

const OFF = { enabled: false, local_head: 'a', remote_head: null, state: 'disabled', last_synced_at: null, error: null };
const DOC = { content: '# Plan\n', head: 'a', stem: 'plan', slug: 'plan', path: '/n/plan.md', local_id: 'Ab3xYz09QrSt' };

function stubBrowser() {
  vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
  const Observer = class { observe() {} unobserve() {} disconnect() {} };
  vi.stubGlobal('ResizeObserver', Observer);
  vi.stubGlobal('IntersectionObserver', Observer);
  vi.stubGlobal('WebSocket', class { addEventListener() {} removeEventListener() {} close() {} send() {} });
}

async function openPage(path: string, hostedAt?: string) {
  vi.resetModules();
  if (hostedAt) vi.stubGlobal('__VERSO_API__', hostedAt);
  vi.stubGlobal('fetch', vi.fn(async (url: string) => {
    const answer = (value: unknown) => new Response(JSON.stringify(value), { headers: { 'content-type': 'application/json' } });
    if (url.includes('/api/sync-status')) {
      polls++;
      return answer(status);
    }
    return answer(/\/api\/doc$/.test(url) ? DOC : []);
  }));
  window.history.replaceState(null, '', path);
  const { default: App } = await import('../App.svelte');
  const { mount, unmount } = await import('svelte');
  const app = mount(App, { target: document.body });
  close = () => unmount(app);
  await vi.waitFor(() => expect(polls).toBe(1), { timeout: 4000 });
}

// Compiling the whole app can take longer than a test's time limit.
beforeAll(async () => {
  stubBrowser();
  await import('../App.svelte');
}, 60_000);

beforeEach(() => {
  vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] });
  vi.spyOn(console, 'error').mockImplementation(() => {});
  stubBrowser();
  polls = 0;
  status = OFF;
});

afterEach(async () => {
  await close?.();
  close = undefined;
  document.body.innerHTML = '';
  window.history.replaceState(null, '', '/');
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

it('shows that syncing stopped, or goes on, while a local page is open', async () => {
  await openPage('/d/Ab3xYz09QrSt');
  status = { ...OFF, error: 'the document was deleted from its server' };
  await vi.advanceTimersByTimeAsync(10_000);
  await vi.waitFor(() => expect(document.body.textContent).toContain('Not syncing: the document was deleted'));

  status = { ...OFF, enabled: true, state: 'synced' };
  await vi.advanceTimersByTimeAsync(10_000);
  await vi.waitFor(() => expect(document.body.textContent).not.toContain('Not syncing'));
});

it('asks a hosted server only once', async () => {
  await openPage('/d/abc123', '/d/abc123');
  await vi.advanceTimersByTimeAsync(30_000);
  expect(polls).toBe(1);
});
