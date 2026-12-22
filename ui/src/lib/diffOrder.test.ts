import { describe, expect, it } from 'vitest';
import { chronologicalOrder, firstParent } from './diffOrder';
import type { Revision } from './types';

function rev(id: string, parents: string[], createdAt: string): Revision {
  return { rev_id: id, parents, contributor: 'c', message: null, created_at: createdAt, content_hash: 'h' };
}

describe('firstParent', () => {
  it('returns the single parent of a normal revision', () => {
    const revisions = [
      rev('a', [], '2026-01-01T00:00:00Z'),
      rev('b', ['a'], '2026-01-02T00:00:00Z'),
    ];
    expect(firstParent('b', revisions)).toBe('a');
  });

  it('returns null for a root revision with no parents', () => {
    const revisions = [rev('a', [], '2026-01-01T00:00:00Z')];
    expect(firstParent('a', revisions)).toBeNull();
  });

  it('resolves to the first parent (index 0) for a merge revision', () => {
    const revisions = [
      rev('a', [], '2026-01-01T00:00:00Z'),
      rev('b', [], '2026-01-02T00:00:00Z'),
      rev('merge', ['a', 'b'], '2026-01-03T00:00:00Z'),
    ];
    expect(firstParent('merge', revisions)).toBe('a');
  });

  it('returns null for an unknown revision id', () => {
    const revisions = [rev('a', [], '2026-01-01T00:00:00Z')];
    expect(firstParent('nope', revisions)).toBeNull();
  });
});

describe('chronologicalOrder', () => {
  it('puts the ancestor first regardless of click order', () => {
    const revisions = [
      rev('a', [], '2026-01-01T00:00:00Z'),
      rev('b', ['a'], '2026-01-02T00:00:00Z'),
    ];
    expect(chronologicalOrder('a', 'b', revisions)).toEqual(['a', 'b']);
    expect(chronologicalOrder('b', 'a', revisions)).toEqual(['a', 'b']);
  });

  it('walks multiple generations of ancestry', () => {
    const revisions = [
      rev('a', [], '2026-01-01T00:00:00Z'),
      rev('b', ['a'], '2026-01-02T00:00:00Z'),
      rev('c', ['b'], '2026-01-03T00:00:00Z'),
    ];
    expect(chronologicalOrder('c', 'a', revisions)).toEqual(['a', 'c']);
  });

  it('falls back to created_at for divergent branches, stable across reselection', () => {
    const revisions = [
      rev('base', [], '2026-01-01T00:00:00Z'),
      rev('left', ['base'], '2026-01-02T00:00:00Z'),
      rev('right', ['base'], '2026-01-03T00:00:00Z'),
    ];
    expect(chronologicalOrder('left', 'right', revisions)).toEqual(['left', 'right']);
    expect(chronologicalOrder('right', 'left', revisions)).toEqual(['left', 'right']);
  });

  it('breaks a created_at tie on divergent branches with an order-independent comparison', () => {
    const revisions = [
      rev('base', [], '2026-01-01T00:00:00Z'),
      rev('left', ['base'], '2026-01-01T00:00:05Z'),
      rev('right', ['base'], '2026-01-01T00:00:05Z'),
    ];
    const forward = chronologicalOrder('left', 'right', revisions);
    const reverse = chronologicalOrder('right', 'left', revisions);
    expect(forward).toEqual(reverse);
  });

  it('breaks a tie on unparseable timestamps with an order-independent comparison', () => {
    const revisions = [
      rev('base', [], '2026-01-01T00:00:00Z'),
      rev('left', ['base'], 'not-a-date'),
      rev('right', ['base'], 'not-a-date'),
    ];
    const forward = chronologicalOrder('left', 'right', revisions);
    const reverse = chronologicalOrder('right', 'left', revisions);
    expect(forward).toEqual(reverse);
  });
});
