import { defineConfig, type ProxyOptions } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

// Backend the dev server proxies to. Defaults to the standard `verso serve`
// port; set VERSO_API_PORT to point at a backend on another port.
const apiTarget = `http://localhost:${process.env.VERSO_API_PORT || '3773'}`;

/** What a document's page, `/d/<local_id>` (12 base62 characters), looks like. */
const DOC_PAGE = /^\/d\/[0-9A-Za-z]{12}\/?$/;

/**
 * Whether the backend redirects `path`. An old URL like `/d/requirements` can
 * look like a local ID, and only the backend knows which documents exist.
 */
async function redirects(path: string): Promise<boolean> {
  try {
    const { status } = await fetch(apiTarget + path, {
      method: 'HEAD',
      headers: { accept: 'text/html' },
      redirect: 'manual',
      signal: AbortSignal.timeout(5000),
    });
    return status >= 300 && status < 400;
  } catch {
    // No backend, or a stalled one: show the app, which reports it.
    return false;
  }
}

/**
 * Proxy to the backend as if the page had been loaded from it: `changeOrigin`
 * rewrites `Host`, and this rewrites `Origin` to match. Only the dev server's
 * own origin is rewritten, so another site's requests still carry theirs.
 */
function toBackend(extra: ProxyOptions = {}): ProxyOptions {
  return {
    target: apiTarget,
    changeOrigin: true,
    configure: (proxy) => {
      const rewriteOrigin: Parameters<typeof proxy.on<'proxyReq'>>[1] = (proxyReq, req) => {
        if (req.headers.origin === `http://${req.headers.host}`) proxyReq.setHeader('origin', apiTarget);
      };
      proxy.on('proxyReq', rewriteOrigin);
      proxy.on('proxyReqWs', rewriteOrigin);
    },
    ...extra,
  };
}

export default defineConfig({
  plugins: [svelte()],
  build: {
    outDir: 'dist',
    sourcemap: true,
  },
  server: {
    proxy: {
      '/api': toBackend({ ws: true }),
      // The document API, and with the daemon as the backend, its own API.
      '/graphql': toBackend({ ws: true }),
      // Document image assets are served by the backend under /assets/
      '/assets': toBackend(),
      // A document's page is the SPA. Everything else is the backend's: its
      // API and WebSocket (`/d/<local_id>/api/...`), the files its relative
      // links reach, and old path URLs, which redirect to the page.
      '/d/': toBackend({
        ws: true,
        bypass: async (req) => {
          const path = (req.url ?? '').split(/[?#]/, 1)[0];
          const isPage = req.headers.accept?.includes('text/html') && DOC_PAGE.test(path);
          return isPage && !(await redirects(path)) ? '/index.html' : undefined;
        },
      }),
    },
  },
});
