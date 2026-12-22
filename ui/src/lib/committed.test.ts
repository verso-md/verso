import { describe, expect, it } from 'vitest';
import { isNewerHead, diskChangeNotice } from './committed';
import type { Revision } from './types';

function rev(id: string, parents: string[]): Revision {
  return { rev_id: id, parents, contributor: 'c', message: null, created_at: '2026-01-01T00:00:00Z', content_hash: 'h' };
}

// base → h → m (our merge) → n (someone else's later save)
const revisions = [rev('base', []), rev('h', ['base']), rev('r', ['base']), rev('m', ['h', 'r']), rev('n', ['m'])];

describe('isNewerHead', () => {
  it('applies a commit that descends from what is shown', () => {
    expect(isNewerHead('m', 'h', revisions)).toBe(true);
    expect(isNewerHead('m', 'base', revisions)).toBe(true);
    expect(isNewerHead('m', null, revisions)).toBe(true);
  });

  it('skips the head already shown', () => {
    expect(isNewerHead('m', 'm', revisions)).toBe(false);
  });

  it('skips a commit whose descendant arrived first (missed echo after a reconnect)', () => {
    expect(isNewerHead('m', 'n', revisions)).toBe(false);
  });

  it('skips when what is shown is newer than the fetched revision list', () => {
    expect(isNewerHead('m', 'unknown-newer', revisions)).toBe(false);
  });

  it('applies over an unrelated head', () => {
    expect(isNewerHead('n', 'r', revisions)).toBe(true);
  });
});

describe('diskChangeNotice', () => {
  const known = { content: 'loaded', head: 'r1' };

  it('shows the notice when the text changes without a new revision', () => {
    expect(diskChangeNotice({ content: 'edited on disk', head: 'r1' }, known, 'loaded')).toBe(true);
  });

  it('leaves it alone for a new revision, e.g. the echo of our own save', () => {
    expect(diskChangeNotice({ content: 'saved', head: 'r2' }, known, 'loaded')).toBeNull();
  });

  it('leaves it alone for a repeat of what is already known', () => {
    expect(diskChangeNotice({ content: 'loaded', head: 'r1' }, known, 'loaded')).toBeNull();
  });

  it('clears it when the file goes back to what the editor started from', () => {
    const buffered = { content: 'edited on disk', head: 'r1' };
    expect(diskChangeNotice({ content: 'loaded', head: 'r1' }, buffered, 'loaded')).toBe(false);
  });

  it('does nothing without a document', () => {
    expect(diskChangeNotice({ content: 'x', head: 'r1' }, null, null)).toBeNull();
  });
});
