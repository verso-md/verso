import { beforeEach, describe, expect, it } from 'vitest';
import { docIdFromPathname, docIdFromUrl, loadRecentDocs, recordRecentDoc } from './recentDocs';

const ORIGIN = 'https://vso.pub';

beforeEach(() => {
  localStorage.clear();
});

describe('docIdFromPathname', () => {
  it('extracts the doc_id from a bare doc path', () => {
    expect(docIdFromPathname('/d/yd6hTjKe4mUB')).toBe('yd6hTjKe4mUB');
  });

  it('extracts the doc_id from a slugged doc path', () => {
    expect(docIdFromPathname('/d/yd6hTjKe4mUB/office-hours-kroket-scale')).toBe('yd6hTjKe4mUB');
  });

  it('handles a trailing slash on the bare path', () => {
    expect(docIdFromPathname('/d/yd6hTjKe4mUB/')).toBe('yd6hTjKe4mUB');
  });

  it('returns null for a non-doc path', () => {
    expect(docIdFromPathname('/')).toBeNull();
    expect(docIdFromPathname('/other')).toBeNull();
  });
});

describe('docIdFromUrl', () => {
  it('extracts the doc_id regardless of origin, slug, or hash', () => {
    expect(docIdFromUrl('https://vso.pub/d/yd6hTjKe4mUB')).toBe('yd6hTjKe4mUB');
    expect(docIdFromUrl('https://vso.pub/d/yd6hTjKe4mUB/office-hours-kroket-scale')).toBe(
      'yd6hTjKe4mUB'
    );
    expect(docIdFromUrl('https://vso.pub/d/yd6hTjKe4mUB#section')).toBe('yd6hTjKe4mUB');
  });

  it('returns null for a malformed URL', () => {
    expect(docIdFromUrl('not a url')).toBeNull();
  });

  it('returns null for a well-formed URL with no doc path', () => {
    expect(docIdFromUrl('https://vso.pub/')).toBeNull();
  });
});

describe('recordRecentDoc', () => {
  it('adds a new entry to an empty list', () => {
    recordRecentDoc(`${ORIGIN}/d/abc123`, 'My Doc', '2026-01-01T00:00:00Z');
    const stored = JSON.parse(localStorage.getItem('verso:recent')!);
    expect(stored).toEqual([{ url: `${ORIGIN}/d/abc123`, title: 'My Doc', visitedAt: '2026-01-01T00:00:00Z' }]);
  });

  it('collapses a bare-URL visit and a slugged-URL visit of the same doc into one entry', () => {
    recordRecentDoc(`${ORIGIN}/d/abc123/some-slug`, 'My Doc', '2026-01-01T00:00:00Z');
    recordRecentDoc(`${ORIGIN}/d/abc123`, 'My Doc', '2026-01-02T00:00:00Z');
    const stored = JSON.parse(localStorage.getItem('verso:recent')!);
    expect(stored).toHaveLength(1);
    expect(stored[0]).toEqual({ url: `${ORIGIN}/d/abc123`, title: 'My Doc', visitedAt: '2026-01-02T00:00:00Z' });
  });

  it('moves a re-visited doc to the front, keeping other entries', () => {
    recordRecentDoc(`${ORIGIN}/d/aaa`, 'A', '2026-01-01T00:00:00Z');
    recordRecentDoc(`${ORIGIN}/d/bbb`, 'B', '2026-01-02T00:00:00Z');
    recordRecentDoc(`${ORIGIN}/d/aaa`, 'A', '2026-01-03T00:00:00Z');
    const stored = JSON.parse(localStorage.getItem('verso:recent')!);
    expect(stored.map((e: { url: string }) => e.url)).toEqual([`${ORIGIN}/d/aaa`, `${ORIGIN}/d/bbb`]);
  });

  it('drops malformed existing rows (missing title/visitedAt) rather than preserving them', () => {
    localStorage.setItem(
      'verso:recent',
      JSON.stringify([{ url: `${ORIGIN}/d/bbb`, title: 'B' }])
    );
    recordRecentDoc(`${ORIGIN}/d/aaa`, 'A', '2026-01-01T00:00:00Z');
    const stored = JSON.parse(localStorage.getItem('verso:recent')!);
    expect(stored).toEqual([{ url: `${ORIGIN}/d/aaa`, title: 'A', visitedAt: '2026-01-01T00:00:00Z' }]);
  });

  it('recovers from malformed top-level JSON instead of silently no-op-ing', () => {
    localStorage.setItem('verso:recent', 'not json');
    recordRecentDoc(`${ORIGIN}/d/aaa`, 'A', '2026-01-01T00:00:00Z');
    const stored = JSON.parse(localStorage.getItem('verso:recent')!);
    expect(stored).toEqual([{ url: `${ORIGIN}/d/aaa`, title: 'A', visitedAt: '2026-01-01T00:00:00Z' }]);
  });

  it('caps the list at 20 entries', () => {
    for (let i = 0; i < 25; i++) {
      recordRecentDoc(`${ORIGIN}/d/doc${i}`, `Doc ${i}`, '2026-01-01T00:00:00Z');
    }
    const stored = JSON.parse(localStorage.getItem('verso:recent')!);
    expect(stored).toHaveLength(20);
    expect(stored[0].url).toBe(`${ORIGIN}/d/doc24`);
  });
});

describe('loadRecentDocs', () => {
  it('returns an empty list when nothing is stored', () => {
    expect(loadRecentDocs(ORIGIN)).toEqual([]);
  });

  it('collapses pre-existing duplicate bare/slugged rows for the same doc_id, keeping the newest', () => {
    localStorage.setItem(
      'verso:recent',
      JSON.stringify([
        { url: `${ORIGIN}/d/abc123/some-slug`, title: 'My Doc (slug)', visitedAt: '2026-01-02T00:00:00Z' },
        { url: `${ORIGIN}/d/abc123`, title: 'My Doc', visitedAt: '2026-01-01T00:00:00Z' },
      ])
    );
    const entries = loadRecentDocs(ORIGIN);
    expect(entries).toEqual([
      { url: `${ORIGIN}/d/abc123/some-slug`, title: 'My Doc (slug)', visitedAt: '2026-01-02T00:00:00Z' },
    ]);
  });

  it('persists the deduped list back to localStorage', () => {
    localStorage.setItem(
      'verso:recent',
      JSON.stringify([
        { url: `${ORIGIN}/d/abc123/some-slug`, title: 'My Doc (slug)', visitedAt: '2026-01-02T00:00:00Z' },
        { url: `${ORIGIN}/d/abc123`, title: 'My Doc', visitedAt: '2026-01-01T00:00:00Z' },
      ])
    );
    loadRecentDocs(ORIGIN);
    const stored = JSON.parse(localStorage.getItem('verso:recent')!);
    expect(stored).toHaveLength(1);
  });

  it('drops unsafe entries (wrong origin or non-doc path) without treating them as duplicates', () => {
    localStorage.setItem(
      'verso:recent',
      JSON.stringify([
        { url: `${ORIGIN}/d/abc123`, title: 'My Doc', visitedAt: '2026-01-01T00:00:00Z' },
        { url: 'https://evil.example/d/abc123', title: 'Evil', visitedAt: '2026-01-01T00:00:00Z' },
        { url: `${ORIGIN}/not-a-doc`, title: 'Not a doc', visitedAt: '2026-01-01T00:00:00Z' },
        { url: `${ORIGIN}/d/`, title: 'No doc_id', visitedAt: '2026-01-01T00:00:00Z' },
      ])
    );
    expect(loadRecentDocs(ORIGIN)).toEqual([
      { url: `${ORIGIN}/d/abc123`, title: 'My Doc', visitedAt: '2026-01-01T00:00:00Z' },
    ]);
  });

  it('drops entries with a missing or non-string title/visitedAt', () => {
    localStorage.setItem(
      'verso:recent',
      JSON.stringify([
        { url: `${ORIGIN}/d/abc123`, title: 'My Doc', visitedAt: '2026-01-01T00:00:00Z' },
        { url: `${ORIGIN}/d/def456`, visitedAt: '2026-01-01T00:00:00Z' },
        { url: `${ORIGIN}/d/ghi789`, title: 'No visitedAt' },
      ])
    );
    expect(loadRecentDocs(ORIGIN)).toEqual([
      { url: `${ORIGIN}/d/abc123`, title: 'My Doc', visitedAt: '2026-01-01T00:00:00Z' },
    ]);
  });

  it('leaves malformed inner JSON alone rather than throwing', () => {
    localStorage.setItem('verso:recent', JSON.stringify([1, 'not an entry', null]));
    expect(loadRecentDocs(ORIGIN)).toEqual([]);
  });

  it('does not rewrite storage when there is nothing to clean up', () => {
    const raw = JSON.stringify([{ url: `${ORIGIN}/d/abc123`, title: 'My Doc', visitedAt: '2026-01-01T00:00:00Z' }]);
    localStorage.setItem('verso:recent', raw);
    loadRecentDocs(ORIGIN);
    expect(localStorage.getItem('verso:recent')).toBe(raw);
  });

  it('leaves malformed top-level storage alone rather than throwing', () => {
    localStorage.setItem('verso:recent', 'not json');
    expect(loadRecentDocs(ORIGIN)).toEqual([]);
  });
});
