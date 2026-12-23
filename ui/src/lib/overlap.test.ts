import { describe, expect, it } from 'vitest';
import { editorsSince, overlapToast } from './overlap';
import type { Contributor, Revision } from './types';

function rev(id: string, parents: string[], contributor: string, createdAt: string): Revision {
  return { rev_id: id, parents, contributor, message: null, created_at: createdAt, content_hash: 'h' };
}

const contributors: Contributor[] = [
  { id: 'sam', name: 'Sam', email: 'sam@example.com' },
  { id: 'kim', name: 'Kim', email: 'kim@example.com' },
  { id: 'me', name: 'Me', email: 'me@example.com' },
];

// base → s1 (Sam) → m1 (merge of s1 and k1, Kim's save on base) → our save r, merged as m2.
const revisions = [
  rev('base', [], 'sam', '2026-01-01T00:00:00Z'),
  rev('s1', ['base'], 'sam', '2026-01-02T00:00:00Z'),
  rev('k1', ['base'], 'kim', '2026-01-03T00:00:00Z'),
  rev('m1', ['k1', 's1'], 'verso-merge', '2026-01-03T00:00:00.001Z'),
  rev('r', ['base'], 'me', '2026-01-04T00:00:00Z'),
  rev('m2', ['m1', 'r'], 'verso-merge', '2026-01-04T00:00:00.001Z'),
];

describe('editorsSince', () => {
  it('names authors behind an auto-merge, newest first', () => {
    expect(editorsSince('m1', 'base', revisions, contributors).map(e => e.label)).toEqual(['Kim', 'Sam']);
  });

  it('skips revisions the base already contains', () => {
    expect(editorsSince('m1', 's1', revisions, contributors).map(e => e.label)).toEqual(['Kim']);
  });

  it('leaves out a contributor whose name is just their ID', () => {
    const idAsName = contributors.map(c => (c.id === 'kim' ? { ...c, name: 'kim' } : c));
    expect(editorsSince('m1', 'base', revisions, idAsName).map(e => e.label)).toEqual(['Sam']);
  });
});

describe('overlapToast', () => {
  it('says ours was kept when the previous HEAD lost', () => {
    const t = overlapToast({ merged: true, client_rev: 'r', lww: 1, lww_loser: 's1' }, 'm2', 'base', revisions, contributors);
    expect(t).toEqual({ message: 'Your save overlapped an edit by Sam. Yours was kept', actionLabel: 'View their version', loser: 's1', agent: false });
  });

  it('names everyone behind a losing auto-merge', () => {
    const t = overlapToast({ merged: true, client_rev: 'r', lww: 2, lww_loser: 'm1' }, 'm2', 'base', revisions, contributors);
    expect(t?.message).toBe('Your save overlapped an edit by Kim and Sam. Yours was kept');
  });

  it('says theirs was kept when the client revision lost', () => {
    const t = overlapToast({ merged: true, client_rev: 'r', lww: 1, lww_loser: 'r' }, 'm2', 'base', revisions, contributors);
    expect(t).toEqual({ message: 'Your save overlapped an edit by Kim and Sam. Theirs was kept', actionLabel: 'View your version', loser: 'r', agent: false });
  });

  it('falls back when revisions are unknown', () => {
    const t = overlapToast({ merged: true, client_rev: 'x', lww: 1, lww_loser: 'y' }, 'z', 'base', [], contributors);
    expect(t?.message).toBe('Your save overlapped an edit by someone else. Yours was kept');
  });

  it('names an agent and the person it acted for', () => {
    const withAgent = [...contributors.filter(c => c.id !== 'kim'), { id: 'kim', name: 'Sam', email: 'sam@example.com', agent: 'claude' }];
    const t = overlapToast({ merged: true, client_rev: 'r', lww: 2, lww_loser: 'm1' }, 'm2', 'base', revisions, withAgent);
    expect(t).toMatchObject({ message: 'Your save overlapped an edit by claude for Sam and Sam. Yours was kept', agent: true });
  });

  it('names an agent whose person has no name', () => {
    const nameless = [{ id: 'sam', name: '', email: 'sam@example.com', agent: 'claude' }];
    const t = overlapToast({ merged: true, client_rev: 'r', lww: 1, lww_loser: 's1' }, 'm2', 'base', revisions, nameless);
    expect(t).toMatchObject({ message: 'Your save overlapped an edit by claude for sam@example.com. Yours was kept', agent: true });
  });

  it('says the whole document was kept when too many lines changed to combine', () => {
    const merge = { merged: true as const, client_rev: 'r', lww: 1, whole_document: true };
    const oursKept = overlapToast({ ...merge, lww_loser: 's1' }, 'm2', 'base', revisions, contributors);
    expect(oursKept).toEqual({
      message: 'Too many lines changed to combine your save with an edit by Sam. Your whole document was kept, without their changes',
      actionLabel: 'View their version', loser: 's1', agent: false,
    });
    const theirsKept = overlapToast({ ...merge, lww_loser: 'r' }, 'm2', 'base', revisions, contributors);
    expect(theirsKept).toEqual({
      message: 'Too many lines changed to combine your save with an edit by Kim and Sam. Their whole document was kept, without your changes',
      actionLabel: 'View your version', loser: 'r', agent: false,
    });
  });

  it('returns null without an LWW loss', () => {
    expect(overlapToast({ merged: true, client_rev: 'r', lww: 0, lww_loser: null }, 'm2', 'base', revisions, contributors)).toBeNull();
  });
});
