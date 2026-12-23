// @vitest-environment node
// @ts-expect-error The UI has no Node type definitions.
import { setDefaultAutoSelectFamilyAttemptTimeout } from 'node:net';
// @ts-expect-error The UI has no Node type definitions.
import { fileURLToPath } from 'node:url';
import { createServer, type InlineConfig, type ViteDevServer } from 'vite';
import { afterAll, beforeAll, expect, it, vi } from 'vitest';

// Runs the real dev server (vite.config.ts) against a stand-in for `verso serve`.
const ID = 'Ab3xYz09QrSt';
const STALLED_ID = 'StalledDoc12';

// The servers listen on only one of localhost's addresses. Node gives up on an
// address after 250 ms, which a busy CI machine can exceed, and the other
// address then refuses the connection.
setDefaultAutoSelectFamilyAttemptTimeout(10_000);

let backend: ViteDevServer;
let vite: ViteDevServer;
let origin: string;

const ui: string = fileURLToPath(new URL('../..', import.meta.url));

/** Start a dev server on a free port. */
async function start(config: InlineConfig): Promise<[ViteDevServer, number]> {
  const server = await createServer({
    root: ui,
    logLevel: 'silent',
    optimizeDeps: { noDiscovery: true },
    server: { port: 0, host: 'localhost', hmr: false, ws: false, watch: null },
    ...config,
  });
  await server.listen();
  const address = server.httpServer!.address();
  if (!address || typeof address === 'string') throw new Error('no port');
  return [server, address.port];
}

beforeAll(async () => {
  let port: number;
  [backend, port] = await start({
    configFile: false,
    plugins: [{
      name: 'backend',
      configureServer({ middlewares }) {
        middlewares.use((req, res) => {
          if (req.originalUrl === `/d/${STALLED_ID}`) return; // never answers
          if (req.originalUrl?.startsWith('/d/requirements')) res.writeHead(307, { location: `/d/${ID}` }).end();
          else res.writeHead(200, { 'content-type': 'text/plain' }).end('backend');
        });
      },
    }],
  });
  vi.stubEnv('VERSO_API_PORT', String(port));
  [vite, port] = await start({ configFile: `${ui}vite.config.ts` });
  origin = `http://localhost:${port}`;
}, 30_000);

afterAll(async () => {
  await vite?.close();
  await backend?.close();
  vi.unstubAllEnvs();
});

const get = (path: string, accept = 'text/html') =>
  fetch(origin + path, { headers: { accept }, redirect: 'manual' });

it.each(['/d/requirements', '/d/requirements/', '/d/requirements?x=1'])(
  'passes on the redirect of an old path URL that looks like a local ID: %s',
  async (path) => {
    const resp = await get(path);
    expect(resp.status).toBe(307);
    expect(resp.headers.get('location')).toBe(`/d/${ID}`);
  },
);

it('answers a document page with the app', async () => {
  const resp = await get(`/d/${ID}`);
  expect(resp.status).toBe(200);
  expect(await resp.text()).toContain('/@vite/client');
});

it('leaves a document page to the backend for other clients', async () => {
  expect(await (await get(`/d/${ID}`, 'text/markdown')).text()).toBe('backend');
});

it("passes the daemon's API on to the backend", async () => {
  expect(await (await get('/graphql')).text()).toBe('backend');
});

it('answers a document page with the app when the backend stalls', async () => {
  const timeout = AbortSignal.timeout.bind(AbortSignal);
  const spy = vi.spyOn(AbortSignal, 'timeout').mockImplementation(() => timeout(50));
  try {
    const resp = await get(`/d/${STALLED_ID}`);
    expect(spy).toHaveBeenCalledWith(5000);
    expect(await resp.text()).toContain('/@vite/client');
  } finally {
    spy.mockRestore();
  }
});

// Last: it stops the backend.
it('answers a document page with the app when the backend is down', async () => {
  await backend.close();
  const resp = await get(`/d/${ID}`);
  expect(resp.status).toBe(200);
  expect(await resp.text()).toContain('/@vite/client');
});
