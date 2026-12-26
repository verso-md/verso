import { describe, it, expect } from 'vitest';
import { commentAuthorLabel, contributorLabel, highlightAuthor, isAuthor, isUnlisted, knownName, UNKNOWN_AUTHOR } from './contributor';

const alice = { id: 'aaaaaaaaaaaaaaaa', name: 'Alice', email: 'alice@example.com' };

describe('isAuthor', () => {
  const by = (contributor: string, contributor_email?: string) => ({ contributor, contributor_email });

  it('goes by the registry, also for an agent, and needs no inline email', () => {
    const agent = { ...alice, id: 'bbbbbbbbbbbbbbbb', agent: 'helper' };
    expect(isAuthor(by(alice.id), [alice], 'Alice@example.com')).toBe(true);
    expect(isAuthor(by(agent.id), [alice, agent], alice.email)).toBe(true);
    expect(isAuthor(by(alice.id, 'bob@example.com'), [alice], 'bob@example.com')).toBe(false);
  });

  it('falls back to the inline email if the registry has none', () => {
    expect(isAuthor(by(alice.id, alice.email), [], alice.email)).toBe(true);
    expect(isAuthor(by(alice.id, alice.email), [{ ...alice, email: '' }], alice.email)).toBe(true);
    expect(isAuthor(by(alice.id), [], alice.email)).toBe(false);
  });

  it('is false for a reserved author, and for a reader without an email', () => {
    expect(isAuthor(by('anonymous', alice.email), [], alice.email)).toBe(false);
    expect(isAuthor(by(alice.id, ''), [], '')).toBe(false);
    expect(isAuthor(by(alice.id), [alice], undefined)).toBe(false);
  });
});

describe('contributorLabel', () => {
  it('uses the registered name', () => {
    expect(contributorLabel(alice.id, [alice])).toEqual({ label: 'Alice', title: undefined });
  });

  it('does not show a name that equals the ID', () => {
    const c = { id: '9aa87e4d34cf9ac1', name: '9aa87e4d34cf9ac1', email: '' };
    expect(contributorLabel(c.id, [c])).toEqual({ label: `${UNKNOWN_AUTHOR} (9aa87e4d)`, title: c.id });
  });

  it('treats an empty name as unknown', () => {
    const c = { id: '9aa87e4d34cf9ac1', name: '', email: '' };
    expect(contributorLabel(c.id, [c])).toEqual({ label: `${UNKNOWN_AUTHOR} (9aa87e4d)`, title: c.id });
  });

  it('treats a missing contributor as unknown', () => {
    expect(contributorLabel('0123456789abcdef', [])).toEqual({
      label: `${UNKNOWN_AUTHOR} (01234567)`,
      title: '0123456789abcdef',
    });
  });

  it('keeps reserved identities readable', () => {
    expect(contributorLabel('anonymous', []).label).toBe('Anonymous');
    expect(contributorLabel('verso-merge', []).label).toBe('verso-merge');
    expect(contributorLabel('session:abc', []).label).toBe('session:abc');
  });
});

describe('contributorLabel with an inline name', () => {
  it('prefers a usable inline name over the registry', () => {
    expect(contributorLabel(alice.id, [alice], 'Alice Inline').label).toBe('Alice Inline');
  });

  it('ignores an inline name equal to the ID', () => {
    expect(contributorLabel(alice.id, [alice], alice.id).label).toBe('Alice');
    expect(contributorLabel('9aa87e4d34cf9ac1', [], '9aa87e4d34cf9ac1')).toEqual({
      label: `${UNKNOWN_AUTHOR} (9aa87e4d)`,
      title: '9aa87e4d34cf9ac1',
    });
  });
});

describe('knownName', () => {
  it('returns null for an ID-as-name record', () => {
    expect(knownName('x1', [{ id: 'x1', name: 'x1', email: '' }])).toBeNull();
  });
});

describe('commentAuthorLabel', () => {
  const id = 'de20ef40aaaaaaaa';

  it('names a just-posted reply whose author is not in the contributors list yet', () => {
    const reply = { contributor: id, contributor_name: 'Verifier' };
    expect(commentAuthorLabel(reply, [alice])).toEqual({ label: 'Verifier', title: undefined });
  });

  it('prefers the registry name over the inline name', () => {
    const c = { contributor: alice.id, contributor_name: 'Old Alice' };
    expect(commentAuthorLabel(c, [alice])).toEqual({ label: 'Alice', title: undefined });
  });

  it('uses the inline name when the registry name is unusable', () => {
    const c = { contributor: id, contributor_name: 'Verifier' };
    expect(commentAuthorLabel(c, [{ id, name: id, email: '' }]).label).toBe('Verifier');
  });

  it('falls back to unknown author without any name', () => {
    expect(commentAuthorLabel({ contributor: id }, [])).toEqual({ label: `${UNKNOWN_AUTHOR} (de20ef40)`, title: id });
    expect(commentAuthorLabel({ contributor: id, contributor_name: id }, []).label).toBe(`${UNKNOWN_AUTHOR} (de20ef40)`);
  });
});

describe('agents', () => {
  const claude = { id: 'fa72eac7a672613c', name: 'Alice', email: 'alice@example.com', agent: 'claude' };
  const shown = (label: string) => ({ label, title: label, agent: true });

  it('names the agent and the person', () => {
    expect(contributorLabel(claude.id, [alice, claude])).toEqual(shown('claude for Alice'));
    expect(commentAuthorLabel({ contributor: claude.id }, [alice, claude])).toEqual(shown('claude for Alice'));
  });

  it('is not hidden by an inline name, which is the person\'s', () => {
    expect(contributorLabel(claude.id, [claude], 'Alice L.')).toEqual(shown('claude for Alice L.'));
    expect(commentAuthorLabel({ contributor: claude.id, contributor_name: 'Alice L.' }, [claude])).toEqual(
      shown('claude for Alice'),
    );
  });

  it('falls back to the inline name, the email, then unknown author', () => {
    const nameless = { ...claude, name: '' };
    expect(commentAuthorLabel({ contributor: claude.id, contributor_name: 'Alice' }, [nameless]).label).toBe('claude for Alice');
    expect(contributorLabel(claude.id, [nameless]).label).toBe('claude for alice@example.com');
    expect(contributorLabel(claude.id, [{ ...nameless, email: '' }]).label).toBe(`claude for ${UNKNOWN_AUTHOR} (fa72eac7)`);
  });

  it('leaves people as they were', () => {
    expect(contributorLabel(alice.id, [alice, claude])).toEqual({ label: 'Alice', title: undefined });
    expect(contributorLabel(alice.id, [{ ...alice, agent: null }]).agent).toBeUndefined();
  });
});

describe('highlightAuthor', () => {
  const claude = { id: 'fa72eac7a672613c', name: '', email: 'alice@example.com', agent: 'claude' };

  it('names an agent as the popovers do, even without a person name', () => {
    expect(highlightAuthor(claude.id, [claude], 'Alice')).toBe('claude for Alice');
    expect(highlightAuthor(claude.id, [claude])).toBe('claude for alice@example.com');
  });

  it('uses the inline name, the registry name, then a short ID for anyone else', () => {
    expect(highlightAuthor(alice.id, [alice], 'Alice Inline')).toBe('Alice Inline');
    expect(highlightAuthor(alice.id, [alice])).toBe('Alice');
    expect(highlightAuthor('0123456789abcdef', [])).toBe('01234567');
    expect(highlightAuthor('verso-merge', [])).toBe('verso-me');
  });
});

describe('isUnlisted', () => {
  it('is true only for an author the list should have but does not', () => {
    expect(isUnlisted('fa72eac7a672613c', [alice])).toBe(true);
    expect(isUnlisted(alice.id, [alice])).toBe(false);
    for (const id of ['anonymous', 'verso-merge', 'session:abc']) expect(isUnlisted(id, [])).toBe(false);
  });
});
