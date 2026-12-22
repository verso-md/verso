import { describe, expect, it } from 'vitest';
import { diffSequences, lineDiff, MAX_LCS_CELLS, similarity, tokenize, trimMarks, wordDiff, type DiffOp } from './diff';

const side = (ops: DiffOp[], keep: 'delete' | 'insert') =>
  ops.filter(o => o.type === 'equal' || o.type === keep).map(o => (keep === 'delete' && o.old !== undefined ? o.old : o.text)).join('');

/** Every word diff must reconstruct both inputs exactly. */
function checkRoundTrip(a: string, b: string): DiffOp[] {
  const ops = wordDiff(a, b);
  expect(side(ops, 'delete')).toBe(a);
  expect(side(ops, 'insert')).toBe(b);
  return ops;
}

describe('tokenize', () => {
  it('splits words, whitespace runs, and punctuation, and round-trips', () => {
    const text = 'Hello,  world! It’s fine.';
    const tokens = tokenize(text);
    expect(tokens.join('')).toBe(text);
    expect(tokens).toContain('Hello');
    expect(tokens).toContain('  ');
    expect(tokens).toContain(',');
  });

  it('keeps emoji with modifiers and combining marks whole', () => {
    expect(tokenize('a 👍🏽 b')).toContain('👍🏽');
    const decomposed = 'café';
    expect(tokenize(decomposed)).toEqual([decomposed]);
  });

  it('returns no tokens for empty input', () => {
    expect(tokenize('')).toEqual([]);
  });
});

describe('wordDiff', () => {
  describe('phrases', () => {
    const phrases = (a: string, b: string) => {
      const ops = wordDiff(a, b, { phrases: true });
      expect(side(ops, 'delete')).toBe(a);
      expect(side(ops, 'insert')).toBe(b);
      return ops;
    };

    it('marks a rewritten phrase as one replacement, not interleaved fragments', () => {
      const a = 'revision history, comments, and suggestions.';
      const b = 'revision history, comments, suggestions, and merges.';
      expect(phrases(a, b)).toEqual([
        { type: 'equal', text: 'revision history, comments, ' },
        { type: 'delete', text: 'and suggestions' },
        { type: 'insert', text: 'suggestions, and merges' },
        { type: 'equal', text: '.' },
      ]);
      // Without the option the word-level alignment stays as it was.
      expect(wordDiff(a, b).filter(op => op.type !== 'equal')).toHaveLength(3);
    });

    it('reads alternating word swaps as one replacement (intended)', () => {
      expect(phrases('the cat sat on the mat today', 'a cat lay on my mat today')).toEqual([
        { type: 'delete', text: 'the cat sat on the' },
        { type: 'insert', text: 'a cat lay on my' },
        { type: 'equal', text: ' mat today' },
      ]);
    });

    it('keeps unchanged words that outweigh the changes around them', () => {
      const ops = phrases('a bug in the parser and the lexer', 'a fix in the parser and the lexer');
      expect(ops.filter(op => op.type !== 'equal')).toEqual([
        { type: 'delete', text: 'bug' },
        { type: 'insert', text: 'fix' },
      ]);
    });

    it('keeps an unchanged word longer than a neighbouring change', () => {
      expect(phrases('a quick brown fox', 'a slow brown dog')).toEqual([
        { type: 'equal', text: 'a ' },
        { type: 'delete', text: 'quick' },
        { type: 'insert', text: 'slow' },
        { type: 'equal', text: ' brown ' },
        { type: 'delete', text: 'fox' },
        { type: 'insert', text: 'dog' },
      ]);
    });

    it('handles a long paragraph without exceeding the argument limit', () => {
      // 300k unchanged tokens around one absorbed phrase.
      const prefix = 'w '.repeat(150_000);
      const a = prefix + 'comments, and suggestions.';
      const b = prefix + 'comments, suggestions, and merges.';
      const ops = phrases(a, b);
      expect(ops.find(op => op.type === 'delete')?.text).toBe('and suggestions');
    });

    it('keeps an unchanged stretch holding a structural placeholder', () => {
      const ops = phrases('one \u001f two', 'uno \u001f dos');
      expect(ops.some(op => op.type === 'equal' && op.text.includes('\u001f'))).toBe(true);
    });
  });

  it('returns a single equal op for identical text', () => {
    expect(checkRoundTrip('same text', 'same text')).toEqual([{ type: 'equal', text: 'same text' }]);
  });

  it('marks an inserted word', () => {
    expect(checkRoundTrip('the fox', 'the quick fox')).toEqual([
      { type: 'equal', text: 'the ' },
      { type: 'insert', text: 'quick ' },
      { type: 'equal', text: 'fox' },
    ]);
  });

  it('marks a deleted word', () => {
    expect(checkRoundTrip('the quick fox', 'the fox')).toEqual([
      { type: 'equal', text: 'the ' },
      { type: 'delete', text: 'quick ' },
      { type: 'equal', text: 'fox' },
    ]);
  });

  it('marks a replacement as deletion then insertion', () => {
    expect(checkRoundTrip('a brown fox', 'a red fox')).toEqual([
      { type: 'equal', text: 'a ' },
      { type: 'delete', text: 'brown' },
      { type: 'insert', text: 'red' },
      { type: 'equal', text: ' fox' },
    ]);
  });

  it('folds whitespace between changed words into one replacement', () => {
    expect(checkRoundTrip('the quick brown fox', 'the slow red fox')).toEqual([
      { type: 'equal', text: 'the ' },
      { type: 'delete', text: 'quick brown' },
      { type: 'insert', text: 'slow red' },
      { type: 'equal', text: ' fox' },
    ]);
  });

  it('handles insertion into and deletion from empty text', () => {
    expect(checkRoundTrip('', 'new')).toEqual([{ type: 'insert', text: 'new' }]);
    expect(checkRoundTrip('old', '')).toEqual([{ type: 'delete', text: 'old' }]);
    expect(checkRoundTrip('', '')).toEqual([]);
  });

  it('diffs accented, CJK, and emoji text by word', () => {
    expect(checkRoundTrip('un café noir', 'un café crème')).toEqual([
      { type: 'equal', text: 'un café ' },
      { type: 'delete', text: 'noir' },
      { type: 'insert', text: 'crème' },
    ]);
    const cjk = checkRoundTrip('我喜欢猫。', '我喜欢狗。');
    expect(cjk.some(o => o.type === 'equal' && o.text.includes('我'))).toBe(true);
    expect(cjk.find(o => o.type === 'delete')?.text).toBe('猫');
    expect(cjk.find(o => o.type === 'insert')?.text).toBe('狗');
    expect(checkRoundTrip('ship it 👍', 'ship it 👍🏽')).toEqual([
      { type: 'equal', text: 'ship it ' },
      { type: 'delete', text: '👍' },
      { type: 'insert', text: '👍🏽' },
    ]);
  });

  it('diffs text spanning several paragraphs', () => {
    const a = 'First para stays.\n\nSecond para has a typo teh.\n\nThird para.';
    const b = 'First para stays.\n\nSecond para has a typo the.\n\nThird para, extended.';
    const ops = checkRoundTrip(a, b);
    expect(ops.filter(o => o.type !== 'equal')).toEqual([
      { type: 'delete', text: 'teh' },
      { type: 'insert', text: 'the' },
      { type: 'insert', text: ', extended' },
    ]);
  });

  it('round-trips a pathological input above the LCS size limit', () => {
    const n = Math.ceil(Math.sqrt(MAX_LCS_CELLS)) + 10;
    const a = Array.from({ length: n }, (_, i) => `a${i}`).join(' ');
    const b = Array.from({ length: n }, (_, i) => `b${i}`).join(' ');
    checkRoundTrip(a, b);
  });
});

describe('wordDiff whitespace', () => {
  it('treats reflowed whitespace as unchanged', () => {
    const ops = checkRoundTrip('hello\nworld foo', 'hello world\nfoo');
    expect(ops.filter(o => o.type !== 'equal')).toEqual([]);
  });
});

describe('diffSequences', () => {
  it('emits deletions before insertions in a change run', () => {
    expect(diffSequences(['x', 'a', 'y'], ['x', 'b', 'y']).map(o => o.type)).toEqual(['equal', 'delete', 'insert', 'equal']);
  });
});

describe('similarity', () => {
  it('is 1 for identical text and 0 for disjoint text', () => {
    expect(similarity(wordDiff('abc def', 'abc def'))).toBe(1);
    expect(similarity(wordDiff('abc', 'xyz'))).toBe(0);
  });
});

describe('lineDiff', () => {
  it('marks words within a changed line', () => {
    const lines = lineDiff('one\ntwo brown three\nfour', 'one\ntwo red three\nfour');
    const removed = lines.find(l => l.type === 'removed')!;
    const added = lines.find(l => l.type === 'added')!;
    expect(removed.text).toBe('-two brown three');
    expect(removed.segments).toEqual([
      { type: 'equal', text: 'two ' },
      { type: 'delete', text: 'brown' },
      { type: 'equal', text: ' three' },
    ]);
    expect(added.segments).toEqual([
      { type: 'equal', text: 'two ' },
      { type: 'insert', text: 'red' },
      { type: 'equal', text: ' three' },
    ]);
  });

  it('leaves unrelated replaced lines unmarked', () => {
    const lines = lineDiff('alpha beta', 'gamma delta');
    expect(lines.map(l => [l.type, l.segments])).toEqual([
      ['removed', undefined],
      ['added', undefined],
    ]);
  });

  it('collapses unchanged lines far from a change', () => {
    const a = Array.from({ length: 20 }, (_, i) => `line ${i}`).join('\n');
    const b = a.replace('line 19', 'line nineteen');
    const lines = lineDiff(a, b);
    expect(lines[0]).toEqual({ type: 'separator', text: '··· 16 unchanged lines ···' });
    expect(lines.filter(l => l.type === 'context')).toHaveLength(3);
  });
});

describe('trimMarks', () => {
  it('moves edge whitespace out of marked spans', () => {
    expect(trimMarks(wordDiff('the fox', 'the quick fox'))).toEqual([
      { type: 'equal', text: 'the ' },
      { type: 'insert', text: 'quick' },
      { type: 'equal', text: ' fox' },
    ]);
  });
});

describe('large inputs', () => {
  it('anchors on unique lines when edits sit at both ends of a long document', () => {
    const n = 3000;
    const a = Array.from({ length: n }, (_, i) => `line ${i}`);
    const b = [...a];
    b[0] = 'first changed';
    b[n - 1] = 'last changed';
    const lines = lineDiff(a.join('\n'), b.join('\n'));
    expect(lines.filter(l => l.type === 'removed')).toHaveLength(2);
    expect(lines.filter(l => l.type === 'added')).toHaveLength(2);
  });
});
