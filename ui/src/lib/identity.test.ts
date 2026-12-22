import { afterEach, describe, expect, it } from 'vitest';
import { get } from 'svelte/store';
import { contributorIdentity, doc, effectiveIdentity, effectiveIdentityFor } from './stores';
import type { Doc } from './types';

const baseDoc: Doc = { content: '', head: null, filename: 'd.md', title: 'd' };

afterEach(() => {
  doc.set(null);
  contributorIdentity.set(null);
});

describe('effectiveIdentityFor', () => {
  it('is null when there is no configured author and nothing entered', () => {
    expect(effectiveIdentityFor(baseDoc, null)).toBeNull();
    expect(effectiveIdentityFor(null, null)).toBeNull();
  });

  it('uses the entered identity when the server has no configured author', () => {
    expect(effectiveIdentityFor({ ...baseDoc, author: null }, { name: 'Dana', email: 'dana@example.com' }))
      .toEqual({ name: 'Dana', email: 'dana@example.com', configured: false });
  });

  it('prefers the configured author, which the server attributes writes to', () => {
    const d = { ...baseDoc, author: { id: 'ff8d9819fc0e12bf', name: 'Alice Example', email: 'alice@example.com' } };
    expect(effectiveIdentityFor(d, { name: 'Dana', email: 'dana@example.com' }))
      .toEqual({ name: 'Alice Example', email: 'alice@example.com', configured: true });
  });
});

describe('effectiveIdentity store', () => {
  it('follows the document and the entered identity', () => {
    expect(get(effectiveIdentity)).toBeNull();
    contributorIdentity.set({ name: 'Dana', email: 'dana@example.com' });
    expect(get(effectiveIdentity)?.name).toBe('Dana');
    doc.set({ ...baseDoc, author: { id: 'ff8d9819fc0e12bf', name: 'Alice Example', email: 'alice@example.com' } });
    expect(get(effectiveIdentity)).toMatchObject({ name: 'Alice Example', configured: true });
  });
});
