// Node 22+ ships an experimental global `localStorage`/`sessionStorage`. Without
// `--localstorage-file` it evaluates to `undefined`, and on newer Node versions
// (e.g. 26) it shadows the jsdom window's storage that vitest copies onto
// globalThis. Point the globals at jsdom's implementation. The override is
// unconditional because reading Node's getter to check it emits a warning.
export {};

declare const jsdom: { window: Window } | undefined;

if (typeof jsdom !== 'undefined') {
  const { window } = jsdom;
  for (const name of ['localStorage', 'sessionStorage'] as const) {
    Object.defineProperty(globalThis, name, {
      configurable: true,
      get: () => window[name],
    });
  }
}
