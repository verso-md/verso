import { describe, expect, it, vi } from 'vitest';
import { acceptedContext, affectedRange, classifySuggestion, certainSpan, locateAnchor, sectionHeading, suggestionPreview as preview } from './suggestionPreview';

// Blocks render with a dir (see addDirAuto); these tests are about structure, so
// drop it and keep assertions like not.toContain('<p>') meaningful.
const stripDir = (html: string) => html.replace(/ dir="(auto|ltr|rtl)"/g, '');
const suggestionPreview = (...args: Parameters<typeof preview>) => {
  const p = preview(...args);
  return {
    ...p,
    currentHtml: stripDir(p.currentHtml),
    suggestedHtml: stripDir(p.suggestedHtml),
    resultHtml: p.resultHtml === null ? null : stripDir(p.resultHtml),
    changeHtml: p.changeHtml === null ? null : stripDir(p.changeHtml),
  };
};

const suggestionKind = (exact: string, replacement: string) => classifySuggestion(exact, replacement).kind;

const anchorIn = (content: string, exact: string, ctx = 8) => {
  const at = content.indexOf(exact);
  return {
    exact,
    prefix: content.slice(Math.max(0, at - ctx), at),
    suffix: content.slice(at + exact.length, at + exact.length + ctx),
  };
};

describe('classifySuggestion', () => {
  it('labels deletions, insertions and replacements', () => {
    expect(suggestionKind('old', '')).toBe('delete');
    expect(suggestionKind('old', '  \n')).toBe('delete');
    expect(suggestionKind('', 'new')).toBe('insert');
    expect(suggestionKind('old', 'new')).toBe('replace');
  });

  it('treats added words with nothing removed as an insertion of those words', () => {
    expect(classifySuggestion('from their inputs', 'from their inputs and the merge rules'))
      .toEqual({ kind: 'insert', removed: '', added: 'and the merge rules', whole: false });
    expect(classifySuggestion('Each revision', 'Each revision, and every merge,'))
      .toEqual({ kind: 'replace', removed: 'Each revision', added: 'Each revision, and every merge,', whole: false });
    expect(classifySuggestion('the old draft', 'old draft'))
      .toEqual({ kind: 'delete', removed: 'the', added: '', whole: false });
    expect(classifySuggestion('Tip.', 'Note: Tip.'))
      .toEqual({ kind: 'insert', removed: '', added: 'Note:', whole: false });
  });

  it('keeps Markdown that would pair with text outside the run as a replacement', () => {
    expect(suggestionKind('a **b', 'a')).toBe('replace');
    expect(suggestionKind('see `x`', 'see `x` and `y`')).toBe('replace');
  });

  it('marks only whole-passage deletions as whole', () => {
    expect(classifySuggestion('gone', '').whole).toBe(true);
    expect(classifySuggestion('the old draft', 'old draft').whole).toBe(false);
  });

  it('treats several separate changes as a replacement', () => {
    expect(suggestionKind('a b c', 'a X b Y c')).toBe('replace');
    expect(suggestionKind('a b c', 'a X c')).toBe('replace');
    expect(suggestionKind('a red dog', 'a big red dog')).toBe('replace');
    // Inside a code span: not a whole-word insertion.
    expect(suggestionKind('the `.verso` store', 'the `.verso.<stem>/` store')).toBe('replace');
    expect(suggestionKind('word', 'words')).toBe('replace');
  });
});

describe('locateAnchor', () => {
  it('picks the occurrence whose prefix and suffix match', () => {
    const content = 'cat one. cat two. cat three.';
    const at = locateAnchor(content, { exact: 'cat', prefix: 'one. ', suffix: ' two' });
    expect(at).toEqual({ start: 9, end: 12 });
  });

  it('takes the match nearest the stored position, counted in code points', () => {
    const same = { exact: 'Same.', prefix: '', suffix: '' };
    const content = '🎉🎉🎉🎉 Same.\n\nSame.\n';
    expect(locateAnchor(content, { ...same, start: 5 })).toEqual({ start: 9, end: 14 });
    expect(locateAnchor(content, { ...same, start: 12 })).toEqual({ start: 16, end: 21 });
    expect(locateAnchor(content, { ...same, start: 9 })).toEqual({ start: 16, end: 21 });
    expect(locateAnchor(content, { ...same, start: 8 })).toEqual({ start: 9, end: 14 });
    expect(locateAnchor(content, same)).toEqual({ start: 9, end: 14 });
  });

  it('finds matches that overlap', () => {
    const a = { exact: 'a a', prefix: '', suffix: '' };
    expect(locateAnchor('a a a', { ...a, start: 2 })).toEqual({ start: 2, end: 5 });
  });

  it('finds every match of repetitive text fast', () => {
    // Comparing it at each position takes over 10 seconds.
    const content = '-'.repeat(1_000_000);
    const half = content.slice(500_000);
    expect(locateAnchor(content, { exact: half, prefix: '-', suffix: '', start: 2_000_000 }))
      .toEqual({ start: 500_000, end: 1_000_000 });
    // Matches of a long text that overlap, and some that don't.
    const long = 'ab'.repeat(40);
    const starts = [0, 2, 100, 102, 104];
    const text = `${long}ab${' '.repeat(18)}${long}abab`;
    const found = starts.map(start => locateAnchor(text, { exact: long, prefix: '', suffix: '', start: start + 1 }));
    expect(found.map(at => at?.start)).toEqual([0, 2, 100, 102, 104]);
    expect(classifySuggestion(half, content).kind).toBe('replace');
  });

  it('stops looking once later matches cannot be nearer', () => {
    const content = 'x ' + 'a '.repeat(10_000);
    const indexOf = vi.spyOn(String.prototype, 'indexOf');
    // Neither offset is that of a match. The second is as far from two of them.
    const found = [1, 5].map(start => locateAnchor(content, { exact: 'a', prefix: '', suffix: '', start }));
    const searches = indexOf.mock.calls.length;
    indexOf.mockRestore();
    expect(found.map(at => at?.start)).toEqual([2, 4]);
    expect(searches).toBeLessThan(10);
  });

  it('returns null when the text is gone', () => {
    expect(locateAnchor('hello world', { exact: 'bye', prefix: '', suffix: '' })).toBeNull();
  });

  it('cannot locate an empty anchor, like the server', () => {
    expect(locateAnchor('ab|cd', { exact: '', prefix: 'ab', suffix: '|cd' })).toBeNull();
  });
});

describe('certainSpan', () => {
  const same = { exact: 'Same.', prefix: '', suffix: '' };
  const lines = '1\n2\n3\n4\n5\n6\n7\n\n';
  const text = `# A\n\n${lines}Same.\n\n# B\n\nSame.\n`;
  const file = text.replaceAll('\n', '\r\n');
  const [first, second] = [text.indexOf('Same.'), text.lastIndexOf('Same.')];

  it('takes offsets for the committed text or for the file, not the nearest copy', () => {
    for (const [start, at] of [
      [first, first],
      [second, second],
      [file.indexOf('Same.'), first],
      [file.lastIndexOf('Same.'), second],
    ]) {
      expect(certainSpan(file, { ...same, start })).toEqual({ start: at, end: at + 5 });
    }
    expect(sectionHeading(file, { ...same, start: second })).toBe('B');
  });

  it('is null when it could be either of two', () => {
    // For neither text.
    expect(certainSpan(file, { ...same, start: second + 1 })).toBeNull();
    // For both, but not the same one.
    const head = 'a\na\na\na\na\na\n\nSame.\n\nSame.\n';
    expect(certainSpan(head.replaceAll('\n', '\r\n'), { ...same, start: 20 })).toBeNull();
    expect(certainSpan('x\n\nSame.\n', { ...same, start: 20 })).toEqual({ start: 3, end: 8 });
  });

  it('follows unique text past an uncommitted edit above it', () => {
    // The offsets are for the committed text, which the page doesn't have.
    const anchor = { exact: '10', prefix: 'The cost is ', suffix: '.', start: 20 };
    const text = 'New.\n\nIntro.\n\nThe cost is 10.\n';
    expect(certainSpan(text, anchor)).toEqual({ start: 26, end: 28 });
    expect(suggestionPreview(text, anchor, '20').resultHtml).toContain('20');
  });

  it('follows decomposed text and a selection of several lines', () => {
    expect(certainSpan('Un Cafe\u0301 noir.\n', { exact: 'Cafe\u0301', prefix: 'Un ', suffix: ' noir.', start: 3 }))
      .toEqual({ start: 3, end: 7 });
    expect(certainSpan('a\r\nb\r\nc\r\n', { exact: 'b\r\nc', prefix: 'a\r\n', suffix: '', start: 3 }))
      .toEqual({ start: 2, end: 5 });
  });
});

describe('affectedRange', () => {
  it('expands to the enclosing paragraph', () => {
    const content = 'First para.\n\nSecond para has words.\n\nThird.';
    const start = content.indexOf('has');
    const r = affectedRange(content, start, start + 3);
    expect(content.slice(r.start, r.end)).toBe('Second para has words.');
  });

  it('narrows a list to the item that changes', () => {
    const content = '- one\n- two\n  - nested here\n- three\n';
    const start = content.indexOf('here');
    const r = affectedRange(content, start, start + 4);
    expect(content.slice(r.start, r.end)).toBe('- nested here');
  });

  it('spans every block a multi-block change touches', () => {
    const content = 'Alpha end.\n\nBeta start.\n\nGamma.';
    const start = content.indexOf('end');
    const end = content.indexOf('start') + 5;
    const r = affectedRange(content, start, end);
    expect(content.slice(r.start, r.end)).toBe('Alpha end.\n\nBeta start.');
  });

  it('keeps a quoted list item with its quote', () => {
    const content = '> - one\n> - two words\n';
    const start = content.indexOf('words');
    const r = affectedRange(content, start, start + 5);
    expect(content.slice(r.start, r.end)).toBe('> - one\n> - two words');
  });
});

describe('suggestionPreview', () => {
  it('previews the copy that accepting replaces in a file with CRLF line endings', () => {
    const lines = '1\n2\n3\n4\n5\n6\n7\n\n';
    const text = `${lines}Same.\n\n- x\n- Same.\n`;
    const start = text.lastIndexOf('Same.');
    const p = suggestionPreview(text.replaceAll('\n', '\r\n'), { exact: 'Same.', prefix: '', suffix: '', start }, 'New.');
    expect(p.resultHtml).toContain('<li>');
  });

  it('previews and labels the block a suggestion on repeated text is for', () => {
    const content = '# A\n\nSame.\n\n# B\n\nSame.\n';
    const anchor = { exact: 'Same.', prefix: '', suffix: '' };
    expect(sectionHeading(content, { ...anchor, start: 5 })).toBe('A');
    expect(sectionHeading(content, { ...anchor, start: 17 })).toBe('B');
    // Not the preview made before for the other one.
    const both = '- x\n- Same.\n\nSame. Here.\n';
    const results = [6, 13].map(start => suggestionPreview(both, { ...anchor, start }, 'New.').resultHtml);
    expect(results[0]).not.toContain('Here');
    expect(results[1]).toContain('Here');
  });

  it('renders both sides as prose, not Markdown', () => {
    const content = 'Intro.\n\n> A short **tour** of the format.\n';
    const p = suggestionPreview(content, anchorIn(content, '> A short **tour**'), '> A quick **tour**');
    expect(p.kind).toBe('replace');
    expect(p.currentHtml).toContain('<blockquote>');
    expect(p.currentHtml).toContain('<strong>tour</strong>');
    expect(p.currentHtml).not.toContain('**');
    expect(p.suggestedHtml).toContain('<strong>tour</strong>');
  });

  it('marks a rewritten phrase as one replacement after accepting', () => {
    const content = 'Verso has revision history, comments, and suggestions.\n';
    const p = suggestionPreview(content, anchorIn(content, 'revision history, comments, and suggestions.'), 'revision history, comments, suggestions, and merges.');
    expect(p.resultHtml).toMatch(/comments, <del class="diff-del">and suggestions<\/del>\s*<ins class="diff-ins[^"]*">suggestions, and merges<\/ins>\./);
  });

  it('shows the whole paragraph after accepting, with tracked changes', () => {
    const content = 'Before.\n\nThe quick brown fox jumps over the lazy dog.\n\nAfter.';
    const p = suggestionPreview(content, anchorIn(content, 'brown'), 'red');
    expect(p.resultHtml).toContain('The quick');
    expect(p.resultHtml).toContain('over the lazy dog.');
    expect(p.resultHtml).toMatch(/<del class="diff-del">brown<\/del>/);
    expect(p.resultHtml).toMatch(/<ins class="diff-ins[^"]*">red<\/ins>/);
    expect(p.resultHtml).not.toContain('Before.');
    expect(p.resultHtml).not.toContain('After.');
  });

  it('marks a deleted passage struck through in context', () => {
    const content = 'Keep this. Drop this sentence. Keep that.';
    const p = suggestionPreview(content, anchorIn(content, ' Drop this sentence.'), '');
    expect(p.kind).toBe('delete');
    expect(p.suggestedHtml).toBe('');
    expect(p.resultHtml).toMatch(/<del class="diff-del">[^<]*Drop this sentence\.[^<]*<\/del>/);
  });

  it('shows the neighbours of a deleted list item, with only that item marked', () => {
    // `verso suggest --delete` anchors the whole line, marker included.
    const content = '# T\n\n- zero\n- one\n- two\n- three\n- four\n\nAfter.\n';
    const p = suggestionPreview(content, anchorIn(content, '- two'), '');
    const html = p.resultHtml!;
    expect(html).toMatch(/<li>one<\/li>\s*<li><del class="diff-del">two<\/del><\/li>\s*<li>three<\/li>/);
    expect(html).not.toContain('zero');
    expect(html).not.toContain('four');
    // The emptied line doesn't loosen the list or mark the neighbours as reformatted.
    expect(html).not.toContain('<p>');
    expect(html).not.toContain('<ins');
    expect(html).not.toContain('diff-block');
  });

  it('shows the one remaining neighbour of a deleted first or last item', () => {
    const content = '1. one\n2. two\n3. three\n';
    // A removed item keeps its number; the others show the one they will have.
    expect(suggestionPreview(content, anchorIn(content, '1. one'), '').resultHtml)
      .toMatch(/<li value="1"><del class="diff-del">one<\/del><\/li>\s*<li value="2">two<\/li>\s*<\/ol>/);
    expect(suggestionPreview(content, anchorIn(content, '3. three'), '').resultHtml)
      .toMatch(/<li value="2">two<\/li>\s*<li value="3"><del class="diff-del">three<\/del>/);
  });

  it('numbers the items after a deleted middle item as they will be', () => {
    const content = '1. one\n2. two\n3. three\n4. four\n';
    expect(suggestionPreview(content, anchorIn(content, '2. two'), '').resultHtml)
      .toMatch(/<li value="1">one<\/li>\s*<li value="2"><del class="diff-del">two<\/del><\/li>\s*<li value="2">three<\/li>/);
  });

  it('leaves bullet lists unnumbered', () => {
    const content = '- a\n- b\n- c\n';
    expect(suggestionPreview(content, anchorIn(content, '- b'), '').resultHtml).not.toContain('value=');
  });

  it('shows the neighbours of a deleted nested item', () => {
    const content = '- a\n    - b\n    - c here\n    - d\n- e\n';
    // From a selection (the marker on), or the CLI (the indentation too).
    for (const exact of ['- c here', '    - c here']) {
      const html = suggestionPreview(content, anchorIn(content, exact), '').resultHtml!;
      expect(html).toMatch(/<li>b<\/li>\s*<li><del class="diff-del">c here<\/del><\/li>\s*<li>d<\/li>/);
      expect(html).not.toContain('<p>');
    }
  });

  it('shows the neighbours of a deleted first nested item', () => {
    const content = '- a\n    - b here\n    - c\n- e\n';
    for (const exact of ['- b here', '    - b here']) {
      const html = suggestionPreview(content, anchorIn(content, exact), '').resultHtml!;
      expect(html).toMatch(/<li><del class="diff-del">b here<\/del><\/li>\s*<li>c<\/li>/);
      // The parent item stays tight.
      expect(html).not.toContain('<p>');
      expect(html).not.toContain('<ins');
    }
  });

  it('shows the neighbours when the deletion takes the line break too', () => {
    const content = '- a\n- b here\n- c\n';
    const html = suggestionPreview(content, anchorIn(content, '- b here\n'), '').resultHtml!;
    expect(html).toMatch(/<li>a<\/li>\s*<li><del class="diff-del">b here<\/del><\/li>\s*<li>c<\/li>/);
  });

  it('keeps the next item in place when a nested deletion takes the line break', () => {
    const content = '- a\n    - b\n    - c here\n    - d\n- e\n';
    const html = suggestionPreview(content, anchorIn(content, '- c here\n'), '').resultHtml!;
    expect(html).toMatch(/<li>b<\/li>\s*<li><del class="diff-del">c here<\/del><\/li>\s*<li>d<\/li>/);
    expect(html).not.toMatch(/<li>b\s*<ul>/);
    expect(html).not.toContain('<pre>');
  });

  it('leaves a whitespace-only replacement as an ordinary edit', () => {
    const content = '- a\n- b\n- c\n';
    const html = suggestionPreview(content, anchorIn(content, '- b'), '\t').resultHtml!;
    // Accepting leaves a blank line: `c` stays a sibling of `a`, not nested under it.
    expect(html).not.toMatch(/<li>a\s*<ul>/);
    expect(html).toContain('c');
  });

  it('shows the neighbours of several deleted items', () => {
    const content = '- a\n- b\n- c\n- d\n';
    const html = suggestionPreview(content, anchorIn(content, '- b\n- c'), '').resultHtml!;
    expect(html).toMatch(/<li>a<\/li>[\s\S]*<del class="diff-del">b<\/del>[\s\S]*<del class="diff-del">c<\/del>[\s\S]*<li>d<\/li>/);
  });

  it('previews a deleted item exactly when its list fits, neighbours and all', () => {
    // The context already spans the whole top-level list, so widening to the
    // neighbours never crosses RESULT_MAX_CHARS on its own.
    const big = `- a\n- b here\n- ${'long '.repeat(5000)}\n`;
    expect(suggestionPreview(big, anchorIn(big, '- b here'), '').resultHtml).toBeNull();
    expect(suggestionPreview(big, anchorIn(big, '- b here'), 'b there').resultHtml).toBeNull();
  });

  it('keeps a deleted only item as a removed block', () => {
    const content = 'Before.\n\n- only\n\nAfter.';
    const html = suggestionPreview(content, anchorIn(content, '- only'), '').resultHtml!;
    expect(html).toContain('diff-block');
    expect(html).not.toContain('Before.');
  });

  it('marks a whole deleted paragraph as a removed block', () => {
    const content = 'One.\n\nGone entirely.\n\nTwo.';
    const p = suggestionPreview(content, anchorIn(content, 'Gone entirely.'), '');
    expect(p.resultHtml).toContain('diff-block');
    expect(p.resultHtml).toContain('Gone entirely.');
  });

  it('keeps the structure of a nested list item', () => {
    const content = '- a\n    - b here\n        - c\n';
    const p = suggestionPreview(content, anchorIn(content, 'here', 4), 'there');
    // `c` stays a sub-list of `b`, not lazy text on b's line.
    expect(p.resultHtml).toMatch(/b there\s*<ul>\s*<li>c<\/li>/);
    expect(p.resultHtml).not.toMatch(/there - c/);
  });

  it('keeps the structure of a tab-indented nested item', () => {
    const content = '- a\n\t- b here\n\t\t- c\n';
    const p = suggestionPreview(content, anchorIn(content, 'here', 4), 'there');
    expect(p.resultHtml).toMatch(/b there\s*<ul>\s*<li>c<\/li>/);
    expect(p.resultHtml).not.toContain('<pre>');
  });

  it('shows a partial change in its anchored text when there is no resulting paragraph', () => {
    const p = suggestionPreview(null, { exact: 'from their inputs', prefix: '', suffix: '' }, 'from their inputs and the merge rules');
    expect(p.kind).toBe('insert');
    expect(p.resultHtml).toBeNull();
    expect(p.changeHtml).toContain('from their inputs');
    expect(p.changeHtml).toMatch(/<ins class="diff-ins[^"]*">and the merge rules<\/ins>/);
  });

  it('has no separate change view when the resulting paragraph shows it', () => {
    const content = 'Kept from their inputs today.';
    const p = suggestionPreview(content, anchorIn(content, 'from their inputs'), 'from their inputs and rules');
    expect(p.resultHtml).not.toBeNull();
    expect(p.changeHtml).toBeNull();
    expect(suggestionPreview(null, { exact: 'gone', prefix: '', suffix: '' }, '').changeHtml).toBeNull();
  });

  it('checks the context of overlapping occurrences, like the server', () => {
    expect(locateAnchor('banana', { exact: 'ana', prefix: 'ban', suffix: '' })).toEqual({ start: 3, end: 6 });
    expect(locateAnchor('banana', { exact: 'ana', prefix: 'b', suffix: '' })).toEqual({ start: 1, end: 4 });
  });

  it('keeps the enclosing item when the anchor starts before a nested marker', () => {
    const content = '- a\n    - b here\n- z\n';
    const exact = '    - b here';
    const start = content.indexOf(exact);
    const r = affectedRange(content, start, start + exact.length);
    expect(content.slice(r.start, r.end)).toBe('- a\n    - b here');
    const p = suggestionPreview(content, anchorIn(content, exact), '    - b there');
    expect(p.resultHtml).not.toContain('<pre>');
    expect(p.resultHtml).toMatch(/<ul>[\s\S]*<ul>[\s\S]*b there/);
  });

  it('renders reference images with their real destination', () => {
    const content = 'Look: ![diagram][fig] here.\n\n[fig]: diagram.png "The diagram"\n';
    const p = suggestionPreview(content, anchorIn(content, 'here'), 'below');
    expect(p.resultHtml).toContain('src="diagram.png"');
    expect(p.resultHtml).not.toContain('src="#"');
  });

  it('shows the Markdown when only a link destination changes', () => {
    const content = 'Read the [guide](old.md) first.';
    const p = suggestionPreview(content, anchorIn(content, '[guide](old.md)'), '[guide](new.md)');
    expect(p.sameRendering).toBe(true);
    expect(p.currentHtml).toContain('title="old.md"');
    expect(p.suggestedHtml).toContain('title="new.md"');
    const q = suggestionPreview(content, anchorIn(content, 'first'), 'second');
    expect(q.sameRendering).toBe(false);
  });

  it('shows a deleted reference definition as source', () => {
    const content = 'See ![d][fig].\n\n[fig]: diagram.png\n';
    const p = suggestionPreview(content, anchorIn(content, '[fig]: diagram.png'), '');
    expect(p.kind).toBe('delete');
    expect(p.currentHtml).toContain('preview-source');
    expect(p.currentHtml).toContain('[fig]: diagram.png');
  });

  it('shows deleted frontmatter as source', () => {
    const content = '---\ntitle: Doc\n---\n\nBody.\n';
    const p = suggestionPreview(content, anchorIn(content, '---\ntitle: Doc\n---\n'), '');
    expect(p.currentHtml).toContain('preview-source');
    expect(p.currentHtml).toContain('title: Doc');
  });

  it('keeps reference definitions out of a partial code fence', () => {
    const content = 'Intro [x][r].\n\n```js\nlet a = 1;\n```\n\n[r]: https://example.com\n';
    const p = suggestionPreview(content, anchorIn(content, '```js'), '```ts');
    expect(p.currentHtml).not.toContain('example.com');
    expect(p.suggestedHtml).not.toContain('example.com');
    expect(p.currentHtml).not.toContain('[r]');
  });

  it('includes the paragraph a heading merges into', () => {
    const content = 'A paragraph\n# Heading\n\nLater.\n';
    const r = acceptedContext(content, content.indexOf('# Heading'), content.indexOf('# Heading') + 9, 'a continuation');
    expect(content.slice(r!.start, r!.end)).toBe('A paragraph\n# Heading');
    const p = suggestionPreview(content, anchorIn(content, '# Heading'), 'a continuation');
    expect(p.resultHtml).toContain('A paragraph');
    expect(p.resultHtml).toContain('a continuation');
    expect(p.resultHtml).not.toContain('Later.');
  });

  it('includes the item a dropped list marker continues', () => {
    const content = '- one\n- two\n- three\n';
    const exact = '- two';
    const start = content.indexOf(exact);
    const r = acceptedContext(content, start, start + exact.length, '  two');
    expect(content.slice(r!.start, r!.end)).toContain('- one');
    expect(content.slice(r!.start, r!.end)).toContain('two');
  });

  it('handles a change in the first block of a document starting with a newline', () => {
    const content = '\nFirst para here.\n\nSecond.\n';
    const start = content.indexOf('here');
    const r = acceptedContext(content, start, start + 4, 'there');
    expect(content.slice(r!.start, r!.end)).toBe('First para here.');
  });

  it('keeps the narrowed item when an edit merges nothing', () => {
    const content = '- one\n- two words\n- three\n';
    const start = content.indexOf('words');
    const r = acceptedContext(content, start, start + 5, 'terms');
    expect(content.slice(r!.start, r!.end)).toBe('- two words');
  });

  it('follows a dropped closing fence to the end of what becomes code', () => {
    const paras = Array.from({ length: 6 }, (_, i) => `Para ${i}.`).join('\n\n');
    const content = `Intro.\n\n\`\`\`\ncode\n\`\`\`\n\n${paras}\n`;
    const fence = content.lastIndexOf('```');
    const r = acceptedContext(content, fence, fence + 3, '');
    expect(r).not.toBeNull();
    expect(content.slice(r!.start, r!.end)).toContain('Para 5.');
    const p = suggestionPreview(content, anchorIn(content, '```\n\nPara 0', 0), '\n\nPara 0');
    expect(p.resultHtml).toContain('Para 5.');
  });

  it('gives up on context it cannot bound within the limit', () => {
    const big = Array.from({ length: 3000 }, (_, i) => `Line ${i} of text.`).join('\n\n');
    const content = `\`\`\`\ncode\n\`\`\`\n\n${big}\n`;
    const fence = content.indexOf('```', 3);
    expect(acceptedContext(content, fence, fence + 3, '')).toBeNull();
  });

  it('resolves the suggested side against the definitions it brings', () => {
    const content = 'See ![d][fig] now.\n\n[fig]: old.png\n';
    const exact = 'See ![d][fig] now.\n\n[fig]: old.png';
    const p = suggestionPreview(content, { exact, prefix: '', suffix: '\n' }, 'See ![d][fig] today.\n\n[fig]: new.png');
    expect(p.currentHtml).toContain('src="old.png"');
    expect(p.suggestedHtml).toContain('src="new.png"');
    expect(p.suggestedHtml).not.toContain('old.png');
    expect(p.resultHtml).toContain('src="new.png"');
  });

  it('keeps a definition the suggestion brings when the anchor is not found', () => {
    const p = suggestionPreview('[fig]: old.png\n', { exact: 'missing', prefix: '', suffix: '' }, '![d][fig]\n\n[fig]: new.png');
    expect(p.suggestedHtml).toContain('src="new.png"');
  });

  it('shows source when only the heading level changes', () => {
    const content = '# Title\n\nBody.';
    const p = suggestionPreview(content, anchorIn(content, '# Title'), '## Title');
    expect(p.sameRendering).toBe(true);
  });

  it('shows an edit to frontmatter as source on both sides', () => {
    const content = '---\ntitle: Old\n---\n\nBody.\n';
    const p = suggestionPreview(content, anchorIn(content, '---\ntitle: Old\n---'), '---\ntitle: New\n---');
    expect(p.currentHtml).toContain('title: Old');
    expect(p.suggestedHtml).toContain('title: New');
    expect(p.currentHtml).toContain('preview-source');
    expect(p.suggestedHtml).toContain('preview-source');
  });

  it('shows remote images as placeholders, but loads relative ones', () => {
    const content = 'Look here.\n';
    const p = suggestionPreview(content, anchorIn(content, 'here'), 'here ![pixel](https://example.com/p.png) and ![local](fig.png)');
    for (const html of [p.suggestedHtml, p.resultHtml!]) {
      expect(html).not.toContain('src="https://example.com');
      expect(html).toContain('[image: pixel]');
      expect(html).toContain('title="https://example.com/p.png"');
      expect(html).toContain('src="fig.png"');
    }
    const q = suggestionPreview(null, { exact: 'x', prefix: '', suffix: '' }, '<picture><source srcset="https://e.com/a.png"><img src="//e.com/b.png"></picture>');
    expect(q.suggestedHtml).not.toContain('srcset');
    expect(q.suggestedHtml).not.toContain('<img');
  });

  it('treats URLs the browser resolves to another host as remote', () => {
    for (const src of ['\\\\evil.example/p.png', '/\\evil.example/p.png', '/\t/evil.example/p.png', 'HTTPS://evil.example/p.png', 'http:evil.example/p.png', ' //evil.example/p.png']) {
      const html = suggestionPreview(null, { exact: 'x', prefix: '', suffix: '' }, `<img alt="t" src="${src.replace(/\t/g, '&#9;')}">`).suggestedHtml;
      // No fetch: a placeholder, or an <img> the sanitizer left without a src.
      expect(html, src).not.toMatch(/<img[^>]*\ssrc=/);
    }
    for (const src of ['fig.png', './a/fig.png', '../fig.png', '/d/doc/fig.png']) {
      const html = suggestionPreview(null, { exact: 'x', prefix: '', suffix: '' }, `![t](${src})`).suggestedHtml;
      expect(html, src).toContain('<img');
    }
  });

  it('finds an insertion past an occurrence inside a word', () => {
    expect(classifySuggestion('cat', 'concat cat')).toEqual({ kind: 'insert', removed: '', added: 'concat', whole: false });
  });

  it('skips the resulting paragraph when asked', () => {
    const content = 'One two three.';
    expect(suggestionPreview(content, anchorIn(content, 'two'), '2', '', false).resultHtml).toBeNull();
  });

  it('turns headings into styled blocks', () => {
    const content = '## Title\n';
    const p = suggestionPreview(content, anchorIn(content, 'Title'), 'Heading');
    expect(p.resultHtml).not.toMatch(/<h[1-6]/);
    expect(p.resultHtml).toContain('preview-heading');
  });

  it('makes links inert and drops heading ids', () => {
    const content = '## Title [link](https://example.com)\n';
    const p = suggestionPreview(content, anchorIn(content, 'Title'), 'Heading');
    expect(p.resultHtml).not.toContain('<a');
    expect(p.resultHtml).not.toContain('id=');
    expect(p.resultHtml).toContain('class="preview-link"');
    expect(p.currentHtml).not.toContain('id=');
  });

  it('resolves reference links against the document', () => {
    const content = 'See [the spec][spec] now.\n\n[spec]: https://example.com\n';
    const p = suggestionPreview(content, anchorIn(content, 'now'), 'today');
    expect(p.resultHtml).toContain('preview-link');
    expect(p.resultHtml).not.toContain('[spec]');
  });

  it('has no resulting paragraph when the anchor is not found or the doc is not loaded', () => {
    expect(suggestionPreview('other text', { exact: 'missing', prefix: '', suffix: '' }, 'x').resultHtml).toBeNull();
    const p = suggestionPreview(null, { exact: 'a', prefix: '', suffix: '' }, 'b');
    expect(p.resultHtml).toBeNull();
    expect(p.currentHtml).toContain('a');
  });

  it('sanitizes raw HTML in suggestion text', () => {
    const p = suggestionPreview(null, { exact: 'x', prefix: '', suffix: '' }, '<img src=x onerror="alert(1)"><script>alert(1)</script>');
    expect(p.suggestedHtml).not.toContain('onerror');
    expect(p.suggestedHtml).not.toContain('<script');
  });

  it('falls back to the plain layout for a blockquote nested 3,000 levels deep', () => {
    const content = 'Intro.\n\n' + '>'.repeat(3000) + ' The quick brown fox.\n';
    const p = suggestionPreview(content, anchorIn(content, 'brown'), 'red');
    expect(p.resultHtml).toBeNull();
    expect(p.changeHtml).toBeNull();
    expect(p.currentHtml).toContain('brown');
    expect(p.suggestedHtml).toContain('red');

    const whole = '>'.repeat(3000) + ' The quick brown fox.';
    const q = suggestionPreview(content, anchorIn(content, whole), '>'.repeat(3000) + ' The quick red fox.');
    expect(q.currentHtml).toContain('preview-source');
    expect(q.resultHtml).toBeNull();
  });
});

describe('sectionHeading', () => {
  const content = '---\ntitle: x\n---\n\nIntro words.\n\n# The *Title*\n\nFirst part.\n\n## Why `verso`\n\n- an item here\n\nSetext\n------\n\nLast words.\n';

  it('names the last heading before the anchor', () => {
    expect(sectionHeading(content, anchorIn(content, 'First part'))).toBe('The Title');
    expect(sectionHeading(content, anchorIn(content, 'an item'))).toBe('Why verso');
    expect(sectionHeading(content, anchorIn(content, 'Last words'))).toBe('Setext');
  });

  it('is null before the first heading, or when the anchor is gone', () => {
    expect(sectionHeading(content, anchorIn(content, 'Intro words'))).toBeNull();
    expect(sectionHeading(content, { exact: 'nowhere', prefix: '', suffix: '' })).toBeNull();
    expect(sectionHeading(null, { exact: 'x', prefix: '', suffix: '' })).toBeNull();
  });

  // Accepting a suggestion earlier on the line rewrites another's prefix; the
  // server re-anchors that one but the page keeps the old anchor.
  it('still finds an anchor whose prefix or suffix has since changed', () => {
    const doc = '# One\n\nThe lazy dog.\n\n# Two\n\nThe quick fox and the lazy cat.\n';
    const stale = { exact: 'lazy', prefix: 'The swift fox and the ', suffix: ' cat.' };
    expect(sectionHeading(doc, stale)).toBe('Two');
    const twoKeepPrefix = { exact: 'lazy', prefix: 'he ', suffix: ' gone' };
    expect(sectionHeading(doc, { ...twoKeepPrefix, start: doc.lastIndexOf('lazy') })).toBe('Two');
    expect(sectionHeading(doc, { ...twoKeepPrefix, start: 0 })).toBe('One');
  });

  // Anchor offsets count code points; emoji take two UTF-16 units each. Ten
  // emoji put the second "note" 10 units past its code-point offset, and the
  // first is only 13 units before it, so read as UTF-16 the first is nearer.
  it('compares start in code points, so emoji before the text don\'t skew it', () => {
    const doc = '😀'.repeat(10) + '\n\n# One\n\nnote\n\n# Two\n\nnote\n';
    const second = Array.from(doc.slice(0, doc.lastIndexOf('note'))).length;
    expect(sectionHeading(doc, { exact: 'note', prefix: '\n', suffix: ' gone', start: second })).toBe('Two');
  });

  it('takes a lone occurrence that lost its context, but not one of several', () => {
    const doc = '# One\n\nThe lazy dog.\n\n# Two\n\nA cat.\n';
    expect(sectionHeading(doc, { exact: 'cat', prefix: 'gone ', suffix: ' gone' })).toBe('Two');
    const twice = doc + '\nAnother cat.\n';
    expect(sectionHeading(twice, { exact: 'cat', prefix: 'gone ', suffix: ' gone', start: 0 })).toBeNull();
  });
});
