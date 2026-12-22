import { describe, expect, it } from 'vitest';
import { bodyPreview, capReplies, earlierRepliesLabel, previewReplies, truncate } from './threadPreview';
import type { Comment } from './types';

function comment(over: Partial<Comment> = {}): Comment {
  return {
    id: 'c1', thread_id: 't', parent_comment_id: 't', contributor: 'x', body: 'hi',
    created_at: '2026-01-01T00:00:00Z', last_modified: '2026-01-01T00:00:00Z', anchor: null, status: 'active',
    ...over,
  };
}

describe('truncate', () => {
  it('keeps short text and cuts long text to maxLen with an ellipsis', () => {
    expect(truncate('abc', 3)).toBe('abc');
    expect(truncate('abcd', 3)).toBe('ab…');
  });

  it('never splits a surrogate pair', () => {
    expect(truncate('a😀b', 3)).toBe('a😀b');
    expect(truncate('a😀bc', 3)).toBe('a😀…');
  });
});

describe('bodyPreview', () => {
  it('uses the first non-empty line', () => {
    expect(bodyPreview('\n   \nsecond line\nthird')).toBe('second line');
  });

  it('truncates to 80 characters', () => {
    const preview = bodyPreview('x'.repeat(120));
    expect(preview).toHaveLength(80);
    expect(preview.endsWith('…')).toBe(true);
  });

  it('trims the line it shows', () => {
    expect(bodyPreview('   Text with leading spaces   ')).toBe('Text with leading spaces');
    expect(bodyPreview('\t\n  indented second\n')).toBe('indented second');
  });

  it('is empty for a blank body', () => {
    expect(bodyPreview('\n  \n')).toBe('');
  });
});

describe('previewReplies', () => {
  const active = comment({ id: 'a' });
  const resolved = comment({ id: 'r', status: 'resolved' });

  it('shows only active replies on an open thread', () => {
    expect(previewReplies([active, resolved], false)).toEqual([active]);
  });

  it('shows every reply on a resolved thread', () => {
    expect(previewReplies([active, resolved], true)).toEqual([active, resolved]);
  });
});

describe('capReplies', () => {
  it('keeps every reply up to the cap', () => {
    expect(capReplies([1, 2, 3])).toEqual({ shown: [1, 2, 3], earlier: 0 });
    expect(capReplies([])).toEqual({ shown: [], earlier: 0 });
  });

  it('keeps the newest replies and counts the earlier ones', () => {
    const replies = Array.from({ length: 20 }, (_, i) => i + 1);
    expect(capReplies(replies)).toEqual({ shown: [18, 19, 20], earlier: 17 });
    expect(capReplies(replies, 1)).toEqual({ shown: [20], earlier: 19 });
  });
});

describe('earlierRepliesLabel', () => {
  it('counts the replies left out', () => {
    expect(earlierRepliesLabel(1)).toBe('+1 earlier reply');
    expect(earlierRepliesLabel(17)).toBe('+17 earlier replies');
  });
});
