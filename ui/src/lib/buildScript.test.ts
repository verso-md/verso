// @vitest-environment node
// @ts-expect-error The UI has no Node type definitions.
import { execFileSync } from 'node:child_process';
// @ts-expect-error The UI has no Node type definitions.
import * as fs from 'node:fs';
// @ts-expect-error The UI has no Node type definitions.
import { tmpdir } from 'node:os';
// @ts-expect-error The UI has no Node type definitions.
import { fileURLToPath } from 'node:url';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

// Every test here starts several processes, which can take longer than the
// default 5s on a busy machine.
vi.setConfig({ testTimeout: 60_000 });

// Runs scripts/build-ui.sh in a throwaway checkout with a stand-in `npm`.
const script: string = fileURLToPath(new URL('../../../scripts/build-ui.sh', import.meta.url));

// Logs each build, and like Vite empties dist first. BUILD_FAILS stops it there.
const NPM = `#!/bin/sh
if [ "$1" = install ]; then
  [ -z "$REWRITES_LOCK" ] || echo rewritten > package-lock.json
  exit 0
fi
echo build >> ../builds
rm -rf dist
[ -z "$BUILD_FAILS" ] || exit 1
mkdir dist && echo built > dist/index.html
`;

let root: string;

beforeEach(() => {
  root = fs.mkdtempSync(`${tmpdir()}/verso build-`);
  for (const dir of ['scripts', 'bin', 'ui/src', 'ui/node_modules']) fs.mkdirSync(`${root}/${dir}`, { recursive: true });
  fs.copyFileSync(script, `${root}/scripts/build-ui.sh`);
  fs.writeFileSync(`${root}/bin/npm`, NPM, { mode: 0o755 });
  write('src/main.ts', 'one');
  write('src/other.ts', 'other');
  write('package-lock.json', '{}');
});
afterEach(() => fs.rmSync(root, { recursive: true, force: true }));

const write = (path: string, text: string) => fs.writeFileSync(`${root}/ui/${path}`, text);

/** Run the script; returns how many builds it ran. Throws if it fails. */
function run(args = ['--if-changed'], env = {}): number {
  const count = () => fs.existsSync(`${root}/builds`) ? fs.readFileSync(`${root}/builds`, 'utf8').split('\n').length - 1 : 0;
  const before = count();
  // @ts-expect-error The UI has no Node type definitions.
  const inherited = process.env;
  execFileSync(`${root}/scripts/build-ui.sh`, args, {
    env: { ...inherited, PATH: `${root}/bin:${inherited.PATH}`, ...env },
    stdio: 'pipe',
  });
  return count() - before;
}

it('builds once, then skips until something changes', () => {
  expect(run()).toBe(1);
  expect(run()).toBe(0);
  write('node_modules/x', 'not an input');
  expect(run()).toBe(0);
  expect(run([])).toBe(1); // without --if-changed it always builds
  expect(run()).toBe(0);
});

it.each([
  ['an edited source file', () => write('src/main.ts', 'two')],
  ['a new file', () => write('src/new.ts', '')],
  ['a deleted file', () => fs.rmSync(`${root}/ui/src/other.ts`)],
  ['a renamed file', () => fs.renameSync(`${root}/ui/src/other.ts`, `${root}/ui/src/another.ts`)],
  ['changed packages', () => write('package-lock.json', '{"a":1}')],
  ['a missing build', () => fs.rmSync(`${root}/ui/dist`, { recursive: true })],
])('rebuilds after %s', (_what, change) => {
  run();
  change();
  expect(run()).toBe(1);
  expect(run()).toBe(0);
});

it("doesn't rebuild because npm install rewrote the lockfile", () => {
  expect(run(undefined, { REWRITES_LOCK: '1' })).toBe(1);
  expect(run()).toBe(0);
});

it("doesn't rebuild because the checkout moved", () => {
  expect(run()).toBe(1);
  const moved = `${root} moved`;
  fs.renameSync(root, moved);
  root = moved;
  expect(run()).toBe(0);
});

it('works with CDPATH set', () => {
  execFileSync('scripts/build-ui.sh', [], {
    cwd: root,
    env: { PATH: `${root}/bin:/usr/bin:/bin`, CDPATH: '.:/' },
    stdio: 'pipe',
  });
  expect(run()).toBe(0);
});

it('fails when the build fails, and builds again next time', () => {
  run();
  write('src/main.ts', 'two');
  expect(() => run(undefined, { BUILD_FAILS: '1' })).toThrow();
  expect(run()).toBe(1);
});
