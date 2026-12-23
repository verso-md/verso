import { describe, it, expect } from 'vitest';
import { isDaemonList, isLocalHome, homeButton, docHref, docFilePath } from './localNav';

describe('isLocalHome', () => {
  it('is /home on a local server', () => {
    expect(isLocalHome({ mode: undefined, api: undefined, pathname: '/home' })).toBe(true);
    expect(isLocalHome({ mode: undefined, api: undefined, pathname: '/home/' })).toBe(true);
  });

  it('is not the hosted home page or a hosted document', () => {
    expect(isLocalHome({ mode: 'home', api: undefined, pathname: '/home' })).toBe(false);
    expect(isLocalHome({ mode: undefined, api: '/d/abc', pathname: '/home' })).toBe(false);
  });

  it('is not any other local page', () => {
    expect(isLocalHome({ mode: undefined, api: undefined, pathname: '/' })).toBe(false);
    expect(isLocalHome({ mode: undefined, api: undefined, pathname: '/d/home' })).toBe(false);
  });
});

describe('homeButton', () => {
  it('hosted: always Home', () => {
    expect(homeButton({ hosted: true, docCount: 0 })).toEqual({ label: 'home', title: 'Home' });
  });

  it('vso.pub: no button (the verso mark is Home)', () => {
    expect(homeButton({ vsoPub: true, hosted: true, docCount: 0 })).toBeNull();
    expect(homeButton({ vsoPub: true, hosted: true, docCount: 5 })).toBeNull();
  });

  it('local single document: no button', () => {
    expect(homeButton({ hosted: false, docCount: 0 })).toBeNull();
    expect(homeButton({ hosted: false, docCount: 1 })).toBeNull();
  });

  it('local, several documents: counts them', () => {
    expect(homeButton({ hosted: false, docCount: 3 })).toEqual({ label: '3 docs', title: 'All documents (3)' });
  });
});

it("the daemon's Home is there for a single document too", () => {
  const doc = { local_id: 'a', path: 'a', title: 'A', filename: 'a.md', default: false };
  expect(isDaemonList([doc])).toBe(true);
  expect(isDaemonList([{ ...doc, default: true }])).toBe(false);
  expect(isDaemonList([])).toBe(false);
  expect(homeButton({ hosted: false, daemon: true, docCount: 1 })).toEqual({ label: 'home', title: 'Home' });
});

describe('docHref / docFilePath', () => {
  const doc = (path: string, filename: string, isDefault = false) => ({ local_id: 'Ab3xYz09QrSt', path, title: 'T', filename, default: isDefault });

  it('default document is under /d/ too (a workspace root is the list)', () => {
    expect(docHref(doc('demo', 'demo.md', true))).toBe('/d/Ab3xYz09QrSt');
  });

  it('names the document by local ID, whatever its path', () => {
    expect(docHref(doc('my designs/a b', 'a b.md'))).toBe('/d/Ab3xYz09QrSt');
  });

  it('file path keeps the directory', () => {
    expect(docFilePath(doc('spec', 'spec.md'))).toBe('spec.md');
    expect(docFilePath(doc('designs/auth', 'auth.md'))).toBe('designs/auth.md');
  });
});
