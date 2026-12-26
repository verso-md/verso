import { afterEach, describe, expect, it } from 'vitest';
import { get } from 'svelte/store';
import { contributorIdentity, doc, effectiveIdentity, effectiveIdentityFor } from './stores';
import type { Doc, DocAuthor } from './types';

const baseDoc: Doc = { content: '', head: null, filename: 'd.md', title: 'd' };
const alice: DocAuthor = {
  id: 'ff8d9819fc0e12bf', name: 'Alice Example', email: 'alice@example.com',
  source: 'git', source_name: 'git config', document_config: '.verso.d/config.toml',
};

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
    const d = { ...baseDoc, author: alice };
    expect(effectiveIdentityFor(d, { name: 'Dana', email: 'dana@example.com' }))
      .toMatchObject({ name: 'Alice Example', email: 'alice@example.com', configured: true, source: 'git config' });
  });

  it('says how to change a configured author, by where it is configured', () => {
    const hint = (author: DocAuthor) => effectiveIdentityFor({ ...baseDoc, author }, null)?.howToChange;
    expect(hint(alice)).toContain('add an [author] with a name and email to .verso.d/config.toml');
    expect(hint({ ...alice, source: 'document', source_name: '.verso.d/config.toml' }))
      .toContain('edit the name and email under [author] in .verso.d/config.toml');
  });
});

describe('effectiveIdentity store', () => {
  it('follows the document and the entered identity', () => {
    expect(get(effectiveIdentity)).toBeNull();
    contributorIdentity.set({ name: 'Dana', email: 'dana@example.com' });
    expect(get(effectiveIdentity)?.name).toBe('Dana');
    doc.set({ ...baseDoc, author: alice });
    expect(get(effectiveIdentity)).toMatchObject({ name: 'Alice Example', configured: true });
  });
});
