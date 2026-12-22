import { svelte } from '@sveltejs/vite-plugin-svelte';
import { defineConfig } from 'vitest/config';

export default defineConfig({
  plugins: [svelte()],
  // Svelte's client build, so tests can mount components in jsdom.
  resolve: { conditions: ['browser'] },
  // anchorFixtures.test.ts reads the shared ../spec/fixtures/anchors.json.
  server: { fs: { allow: ['.', '../spec/fixtures'] } },
  test: {
    environment: 'jsdom',
    include: ['src/**/*.test.ts'],
    // Restores jsdom's localStorage/sessionStorage, which newer Node versions shadow.
    setupFiles: ['src/test/setup.ts'],
    // Lets editorHighlight.test.ts read the palette with `app.css?raw`;
    // CSS is otherwise stubbed out to an empty string in tests.
    css: { include: [/app\.css/] },
  },
});
