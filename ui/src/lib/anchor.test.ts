import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  anchorAfterCommit,
  buildAnchorFromUtf16,
  buildAnchorsFromUtf16,
  buildAnchorUsv,
  buildSourceElementIndex,
  buildTextIndex,
  findExactOffsetInMarkdown,
  findTextBySourcePosition,
  findTextInDom,
  markdownToPlainText,
  referenceDefinitionsSource,
  wrapRange,
  releaseKeptMarks,
  scrollToAndHighlight,
} from './anchor';

function el(html: string): HTMLElement {
  const div = document.createElement('div');
  div.innerHTML = html;
  return div;
}

describe('markdownToPlainText', () => {
  it('strips emphasis and code span markers', () => {
    expect(markdownToPlainText('This sentence contains *emphasized* text and a `code span`.')).toBe(
      'This sentence contains emphasized text and a code span.',
    );
  });

  it('strips strong and link syntax', () => {
    expect(markdownToPlainText('A **bold** claim with a [link](https://example.com).')).toBe(
      'A bold claim with a link.',
    );
  });

  it('leaves plain text untouched', () => {
    const plain = 'A plain line with no markdown at all for comparison.';
    expect(markdownToPlainText(plain)).toBe(plain);
  });

  it('does not corrupt snake_case identifiers', () => {
    expect(markdownToPlainText('call some_function_name here')).toBe('call some_function_name here');
  });

  it('inserts a separator at block boundaries (paragraph/list/paragraph)', () => {
    expect(markdownToPlainText('Para one:\n\n- Item A\n- Item B\n\nPara two.')).toBe(
      'Para one: Item A Item B Para two.',
    );
  });

  it('separates GFM table cells', () => {
    const table = '| A | B |\n| --- | --- |\n| one | two |\n| three | four |\n';
    expect(markdownToPlainText(table)).toBe('A B one two three four');
  });

  it('does not over-separate within a blockquote', () => {
    expect(markdownToPlainText('> quoted text here')).toBe('quoted text here');
  });

  it('does not over-separate within a nested list', () => {
    expect(markdownToPlainText('- outer item\n  - inner item\n')).toBe('outer item inner item');
  });
});

describe('markdownToPlainText: image alt text', () => {
  it('omits image alt text, as Selection.toString() and reanchor.rs step 2c do', () => {
    expect(markdownToPlainText('See **this** ![diagram](d.png) figure.')).toBe('See this  figure.');
    expect(markdownToPlainText('See ![diagram][d] figure.\n\n[d]: d.png')).toBe('See  figure.');
  });

  it('omits image alt text inside table cells', () => {
    expect(markdownToPlainText('| a ![x](x.png) | b |\n|---|---|\n')).toBe('a  b');
  });
});

describe('findExactOffsetInMarkdown', () => {
  it("excludes the source's trailing newline when the match ends the last block", () => {
    for (const source of ['Intro.\n\nA\n\nB\n', 'Intro.\n\nA\n\nB\n\nC\n']) {
      const hit = findExactOffsetInMarkdown(source, 'A B');
      expect(hit).not.toBeNull();
      expect(source.slice(hit!.start, hit!.end)).toBe('A\n\nB');
    }
  });

  it('keeps closing delimiters when the last block ends in a delimited construct', () => {
    const source = 'Intro.\n\nsee **bold**\n';
    const hit = findExactOffsetInMarkdown(source, 'see bold');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('see **bold**');
  });

  it('ends at the last contributing run when only a definition follows', () => {
    const source = 'Intro.\n\nA\n\nB\n\n[x]: https://example.com\n';
    const hit = findExactOffsetInMarkdown(source, 'A B');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('A\n\nB');
  });

  it('keeps the closing fence when a selection crosses into a final fenced block', () => {
    const source = 'Intro:\n\n```\nhello world\n```\n';
    const hit = findExactOffsetInMarkdown(source, 'Intro: hello world');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('Intro:\n\n```\nhello world\n```');
  });

  it('does not extend to the closing fence when the selection ends inside the code', () => {
    const source = 'Intro:\n\n```\nhello world\n```\n';
    const hit = findExactOffsetInMarkdown(source, 'Intro: hello');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('Intro:\n\n```\nhello');
  });

  it('includes the whole raw entity when the match ends in a decoded `&amp;`', () => {
    const source = 'Intro.\n\nA\n\nB &amp;amp;\n';
    const hit = findExactOffsetInMarkdown(source, 'A B &amp;');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('A\n\nB &amp;amp;');
  });

  it('keeps the setext underline when a selection crosses into a final setext heading', () => {
    const source = 'Intro.\n\nTitle\n=====\n';
    const hit = findExactOffsetInMarkdown(source, 'Intro. Title');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('Intro.\n\nTitle\n=====');
  });

  it('does not extend over an unselected image inside a final heading', () => {
    for (const [heading, expected] of [
      ['Title![x](x.png)\n=====', 'Title'],
      ['# Title![x](x.png)', '# Title'],
    ]) {
      const source = `Intro.\n\n${heading}\n`;
      const hit = findExactOffsetInMarkdown(source, 'Intro. Title');
      expect(hit).not.toBeNull();
      expect(source.slice(hit!.start, hit!.end)).toBe(`Intro.\n\n${expected}`);
    }
  });

  it('does not shift matches in blocks after a decoded entity', () => {
    const source = 'Intro.\n\nA &amp;amp;\n\nB C\n\nD\n';
    const hit = findExactOffsetInMarkdown(source, 'B C');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('B C');
  });

  it('does not treat an indented code block as fenced', () => {
    const source = 'Intro:\n\n    code line\n';
    const hit = findExactOffsetInMarkdown(source, 'Intro: code line');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('Intro:\n\n    code line');
  });

  it('keeps the setext underline when a heading opens with inline markup', () => {
    const source = 'Intro.\n\n**Bold** Title\n=====\n';
    const hit = findExactOffsetInMarkdown(source, 'Bold Title');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('**Bold** Title\n=====');
  });

  it('stops before an unselected reference-style image', () => {
    const source = 'Intro.\n\nTitle![x][img] after\n\n[img]: x.png\n';
    const hit = findExactOffsetInMarkdown(source, 'Intro. Title');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('Intro.\n\nTitle');
  });

  it('locates a selection spanning an image, which contributes no text', () => {
    const source = 'Intro.\n\nSee **this** ![diagram](d.png) figure.\n';
    const hit = findExactOffsetInMarkdown(source, 'this figure');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('**this** ![diagram](d.png) figure');
  });

  it('locates a selection across a block holding only an image', () => {
    const source = 'Intro.\n\nA\n\n![x](y.png)\n\nB\n\nC\n';
    const hit = findExactOffsetInMarkdown(source, 'A B');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('A\n\n![x](y.png)\n\nB');
  });

  it('ends a selection that stops right before an image at the image, not after it', () => {
    const source = 'Intro.\n\nA **bold** text![diagram](d.png) after.\n';
    const hit = findExactOffsetInMarkdown(source, 'A bold text');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('A **bold** text');

    const paraStart = source.indexOf('A **bold**');
    const bounded = findExactOffsetInMarkdown(source, 'A bold text', { start: paraStart, end: source.length - 1 });
    expect(bounded).not.toBeNull();
    expect(source.slice(bounded!.start, bounded!.end)).toBe('A **bold** text');

    const emphasis = 'Intro.\n\n**prefix** a![alt](x.png)*b*\n';
    const hit2 = findExactOffsetInMarkdown(emphasis, 'prefix a');
    expect(hit2).not.toBeNull();
    expect(emphasis.slice(hit2!.start, hit2!.end)).toBe('**prefix** a');
  });

  it('does not match image alt text', () => {
    expect(findExactOffsetInMarkdown('See ![diagram](d.png) here.\n', 'diagram')).toBeNull();
  });

  it('locates a selection spanning a list item and backticks not present in raw source', () => {
    const source = '- first item\n- second `code` item\n- third item\n';
    // Rendered selection text: no `- ` markers, no backticks around "code".
    const rendered = 'second code item';
    const hit = findExactOffsetInMarkdown(source, rendered);
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('second `code` item');
  });

  it('locates a selection spanning two paragraphs', () => {
    const source = 'First paragraph ends here.\n\nSecond paragraph *starts* here.';
    const rendered = 'ends here. Second paragraph starts here.';
    const hit = findExactOffsetInMarkdown(source, rendered);
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('ends here.\n\nSecond paragraph *starts* here.');
  });

  it('returns null when the text does not occur', () => {
    expect(findExactOffsetInMarkdown('Some plain text here.', 'not present')).toBeNull();
  });

  it('returns null when the text occurs more than once (ambiguous)', () => {
    const source = '- repeat\n- repeat\n';
    expect(findExactOffsetInMarkdown(source, 'repeat')).toBeNull();
  });

  it('resolves a match ending exactly at a block boundary to the end of that block, not the start of the next', () => {
    // Regression test: the synthetic space inserted between blocks must map back to the
    // end of the *preceding* block, not the start of the following one, or a selection
    // confined to "first item" would spill into the next list item's "- " marker.
    const source = '- first item\n- second item\n';
    const hit = findExactOffsetInMarkdown(source, 'first item');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('first item');
  });

  it('excludes inline HTML tag markup from the searchable plain text', () => {
    const source = 'before <span>x</span> after this.';
    // A real DOM selection never contains literal tag markup for rendered inline HTML.
    const hit = findExactOffsetInMarkdown(source, 'before x after this.');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe(source);
  });

  it('includes visible text from block-level HTML while excluding its tag markup', () => {
    const source = 'Before block.\n\n<div>inside</div>\n\nAfter block.';
    const hit = findExactOffsetInMarkdown(source, 'Before block. inside After block.');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe(source);
  });

  it('maps offsets correctly across an astral character', () => {
    const source = '😀 hello world';
    const hit = findExactOffsetInMarkdown(source, 'hello world');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('hello world');
  });

  it('inserts a separator between adjacent table cells', () => {
    const source = '| A | B |\n| --- | --- |\n| a1 | b1 |\n';
    const hit = findExactOffsetInMarkdown(source, 'a1 b1');
    expect(hit).not.toBeNull();
    expect(source.slice(hit!.start, hit!.end)).toBe('a1 | b1');
  });

  it('locates a selection starting partway through inline code at the correct offset, not shifted by the backtick', () => {
    const source = 'Some `xyz` text here.';
    const hit = findExactOffsetInMarkdown(source, 'yz text here.');
    expect(hit).not.toBeNull();
    // Widened to the whole code span: `yz\` text here.` would render with a stray backtick.
    expect(source.slice(hit!.start, hit!.end)).toBe('`xyz` text here.');
  });
});

describe('findExactOffsetInMarkdown: selections with an endpoint inside inline markup', () => {
  /** Map a rendered selection to an anchor the way CommentTooltip's buildAnchor does. */
  function anchorFor(source: string, selected: string) {
    const hit = findExactOffsetInMarkdown(source, selected);
    expect(hit).not.toBeNull();
    return buildAnchorFromUtf16(source, 'rev1', hit!.start, hit!.end);
  }

  /** The anchor is a contiguous source slice whose rendering contains the selection, and
   *  the highlight resolver finds it in the rendered DOM. */
  function expectResolvable(source: string, html: string, selected: string, expectedExact: string) {
    const anchor = anchorFor(source, selected);
    expect(anchor.exact).toBe(expectedExact);
    const chars = Array.from(source);
    expect(chars.slice(anchor.start, anchor.end).join('')).toBe(anchor.exact);
    const rendered = markdownToPlainText(anchor.exact);
    expect(rendered).toContain(selected);
    const range = findTextInDom(el(html), anchor.exact, anchor.prefix, anchor.suffix);
    expect(range).not.toBeNull();
    expect(range!.toString()).toBe(rendered);
  }

  it('repro: selection starting at the beginning of a code span', () => {
    const source = 'Local-first authoring: a content-addressed `.verso` store next to it.';
    const html = '<p>Local-first authoring: a content-addressed <code>.verso</code> store next to it.</p>';
    expectResolvable(source, html, '.verso store next', '`.verso` store next');
  });

  it('selection starting partway through a code span', () => {
    expectResolvable('Use `.verso` store here.', '<p>Use <code>.verso</code> store here.</p>', 'verso store', '`.verso` store');
  });

  it('selection ending inside a code span', () => {
    expectResolvable('Run the `verso commit` command.', '<p>Run the <code>verso commit</code> command.</p>', 'Run the verso', 'Run the `verso commit`');
  });

  it('selection ending at the end of a code span that closes the block', () => {
    expectResolvable('Run the `verso commit`', '<p>Run the <code>verso commit</code></p>', 'the verso commit', 'the `verso commit`');
  });

  it('selection starting inside emphasis', () => {
    expectResolvable('An *emphasized phrase* then text.', '<p>An <em>emphasized phrase</em> then text.</p>', 'phrase then', '*emphasized phrase* then');
  });

  it('selection ending inside emphasis', () => {
    expectResolvable('An *emphasized phrase* then text.', '<p>An <em>emphasized phrase</em> then text.</p>', 'An emphasized', 'An *emphasized phrase*');
  });

  it('selection starting inside strong', () => {
    expectResolvable('Some **bold words** follow.', '<p>Some <strong>bold words</strong> follow.</p>', 'bold words follow', '**bold words** follow');
  });

  it('selection ending inside strong', () => {
    expectResolvable('Some **bold words** follow.', '<p>Some <strong>bold words</strong> follow.</p>', 'Some bold', 'Some **bold words**');
  });

  it('selection starting inside link text', () => {
    expectResolvable(
      'See [the spec page](https://example.com) for details.',
      '<p>See <a href="https://example.com">the spec page</a> for details.</p>',
      'spec page for',
      '[the spec page](https://example.com) for',
    );
  });

  it('selection ending inside link text', () => {
    expectResolvable(
      'See [the spec page](https://example.com) for details.',
      '<p>See <a href="https://example.com">the spec page</a> for details.</p>',
      'See the spec',
      'See [the spec page](https://example.com)',
    );
  });

  it('selection starting inside nested emphasis within strong', () => {
    expectResolvable('X **a *b c* d** e.', '<p>X <strong>a <em>b c</em> d</strong> e.</p>', 'c d e', '**a *b c* d** e');
  });

  it('selection inside strong that starts inside nested emphasis widens only to the emphasis', () => {
    expectResolvable('X **a *b c* d** e.', '<p>X <strong>a <em>b c</em> d</strong> e.</p>', 'c d', '*b c* d');
  });

  it('selection starting at the beginning of a construct renders exactly as selected', () => {
    for (const [source, selected] of [
      ['Use `.verso` store here.', '.verso store'],
      ['An *emphasized phrase* then.', 'emphasized phrase then'],
      ['Some **bold words** follow.', 'bold words follow'],
      ['See ~~old text~~ here.', 'old text here'],
      ['See [the spec](https://example.com) now.', 'the spec now'],
    ]) {
      expect(markdownToPlainText(anchorFor(source, selected).exact)).toBe(selected);
    }
  });

  it('selection ending inside strikethrough', () => {
    expect(anchorFor('Was ~~old text~~ here.', 'Was old').exact).toBe('Was ~~old text~~');
  });

  it('selection ending just before an adjacent construct does not pull it in', () => {
    expect(anchorFor('para\n\n(`code`) tail', 'para (').exact).toBe('para\n\n(');
    expect(anchorFor('para\n\nsee ("**bold**") tail', 'para see ("').exact).toBe('para\n\nsee ("');
    expect(anchorFor('*a* (`code`) tail', 'a (').exact).toBe('*a* (');
    expect(anchorFor('para\n\nx[link](u) tail', 'para x').exact).toBe('para\n\nx');
    expect(anchorFor('x `a`**b** y', 'x a').exact).toBe('x `a`');
    expect(anchorFor('para\n\nx**`code`** y', 'para x').exact).toBe('para\n\nx');
  });

  it('multi-block selection whose second block starts inside a construct', () => {
    expect(anchorFor('First para.\n\n`code` second para.', 'para. code second').exact).toBe(
      'para.\n\n`code` second',
    );
  });

  it('does not widen over a bare-URL autolink, which has no delimiters', () => {
    expect(anchorFor('Visit https://example.com **today**.', 'example.com today').exact).toBe(
      'example.com **today**',
    );
  });

  it('still widens an angle-bracket autolink', () => {
    expect(anchorFor('Visit <https://example.com> today.', 'example.com today').exact).toBe(
      '<https://example.com> today',
    );
  });

  describe('reference links with the definition in a later block', () => {
    const doc = 'See [the spec][ref] now and [docs] later.\n\nMore text.\n\n[ref]: https://example.com\n[docs]: https://docs.example.com\n';
    const para = doc.slice(0, doc.indexOf('\n\n'));
    const html = '<p data-source-start="0" data-source-end="41">See <a href="https://example.com">the spec</a> now and <a href="https://docs.example.com">docs</a> later.</p>';

    it('collects the definitions', () => {
      expect(referenceDefinitionsSource(doc)).toBe('[ref]: #\n[docs]: #');
    });

    it('widens a full reference link and the anchor highlights', () => {
      const hit = findExactOffsetInMarkdown(doc, 'spec now', { start: 0, end: para.length });
      expect(hit).not.toBeNull();
      const anchor = buildAnchorFromUtf16(doc, 'rev1', hit!.start, hit!.end);
      expect(anchor.exact).toBe('[the spec][ref] now');
      const defs = referenceDefinitionsSource(doc);
      const range = findTextInDom(el(html), anchor.exact, anchor.prefix, anchor.suffix, undefined, defs);
      expect(range?.toString()).toBe('the spec now');
      const bySource = findTextBySourcePosition(el(html), anchor.exact, anchor.start, anchor.end, undefined, defs);
      expect(bySource?.toString()).toBe('the spec now');
    });

    it('widens a shortcut reference link and the anchor highlights', () => {
      const hit = findExactOffsetInMarkdown(doc, 'and docs', { start: 0, end: para.length });
      expect(hit).not.toBeNull();
      const anchor = buildAnchorFromUtf16(doc, 'rev1', hit!.start, hit!.end);
      expect(anchor.exact).toBe('and [docs]');
      const range = findTextInDom(el(html), anchor.exact, anchor.prefix, anchor.suffix, undefined, referenceDefinitionsSource(doc));
      expect(range?.toString()).toBe('and docs');
    });

    it('does not match without the definitions', () => {
      expect(findExactOffsetInMarkdown(para, 'spec now')).toBeNull();
    });

    it('resolves against a multiline definition inside a blockquote', () => {
      const src = 'See [the spec][ref] now.\n\n> [ref]: /url\n>   "A title"\n';
      const p = src.slice(0, src.indexOf('\n\n'));
      const defs = referenceDefinitionsSource(src);
      expect(defs).toBe('[ref]: #');
      const markup = '<p data-source-start="0" data-source-end="24">See <a href="/url" title="A title">the spec</a> now.</p>';
      const hit = findExactOffsetInMarkdown(src, 'spec now', { start: 0, end: p.length });
      expect(hit).not.toBeNull();
      const anchor = buildAnchorFromUtf16(src, 'rev1', hit!.start, hit!.end);
      expect(anchor.exact).toBe('[the spec][ref] now');
      expect(findTextInDom(el(markup), anchor.exact, anchor.prefix, anchor.suffix, undefined, defs)?.toString()).toBe(
        'the spec now',
      );
      expect(findTextBySourcePosition(el(markup), anchor.exact, anchor.start, anchor.end, undefined, defs)?.toString()).toBe(
        'the spec now',
      );
    });

    it('resolves a selection ending inside a fenced code block when the document has definitions', () => {
      const src = 'Intro:\n\n```\nhello world\n```\n\n[ref]: /url\n';
      const defs = referenceDefinitionsSource(src);
      const markup =
        '<p data-source-start="0" data-source-end="6">Intro:</p><pre data-source-start="8" data-source-end="27"><code>hello world\n</code></pre>';
      const end = src.indexOf('hello') + 'hello'.length;
      const anchor = buildAnchorFromUtf16(src, 'rev1', 0, end);
      expect(anchor.exact).toBe('Intro:\n\n```\nhello');
      const range = findTextInDom(el(markup), anchor.exact, anchor.prefix, anchor.suffix, undefined, defs);
      expect(range?.toString()).toBe('Intro:hello');
      const bySource = findTextBySourcePosition(el(markup), anchor.exact, anchor.start, anchor.end, undefined, defs);
      expect(bySource?.toString()).toBe('Intro:hello');
    });

    it('keeps non-ASCII whitespace in a label, which CommonMark does not collapse', () => {
      const src = 'See [the spec][api\u00a0ref] now.\n\n[api\u00a0ref]: /url\n';
      const defs = referenceDefinitionsSource(src);
      expect(defs).toBe('[api\u00a0ref]: #');
      const markup = '<p>See <a href="/url">the spec</a> now.</p>';
      const hit = findExactOffsetInMarkdown(src, 'spec now');
      expect(hit).not.toBeNull();
      const anchor = buildAnchorFromUtf16(src, 'rev1', hit!.start, hit!.end);
      expect(anchor.exact).toBe('[the spec][api\u00a0ref] now');
      expect(findTextInDom(el(markup), anchor.exact, anchor.prefix, anchor.suffix, undefined, defs)?.toString()).toBe(
        'the spec now',
      );
    });

    it('disambiguates repeated text using reference-bearing context', () => {
      const src = '[left] **same** tail. [right] **same** tail.\n\n[left]: /l\n[right]: /r\n';
      const defs = referenceDefinitionsSource(src);
      const markup =
        '<p><a href="/l">left</a> <strong>same</strong> tail. <a href="/r">right</a> <strong>same</strong> tail.</p>';
      const start = src.lastIndexOf('**same** tail.');
      const anchor = buildAnchorFromUtf16(src, 'rev1', start, start + '**same** tail.'.length);
      const root = el(markup);
      const range = findTextInDom(root, anchor.exact, anchor.prefix, anchor.suffix, undefined, defs);
      expect(range?.toString()).toBe('same tail.');
      const before = document.createRange();
      before.setStart(root.firstChild!, 0);
      before.setEnd(range!.startContainer, range!.startOffset);
      expect(before.toString()).toBe('left same tail. right ');
    });

    it('keeps the brackets of undefined bracketed text next to a reference link', () => {
      const src = 'See [the spec][ref] [optional] now.\n\n[ref]: https://example.com\n';
      const p = src.slice(0, src.indexOf('\n\n'));
      const defs = referenceDefinitionsSource(src);
      const markup =
        '<p data-source-start="0" data-source-end="35">See <a href="https://example.com">the spec</a> [optional] now.</p>';
      const hit = findExactOffsetInMarkdown(src, 'spec [optional] now', { start: 0, end: p.length });
      expect(hit).not.toBeNull();
      const anchor = buildAnchorFromUtf16(src, 'rev1', hit!.start, hit!.end);
      expect(anchor.exact).toBe('[the spec][ref] [optional] now');
      const range = findTextInDom(el(markup), anchor.exact, anchor.prefix, anchor.suffix, undefined, defs);
      expect(range?.toString()).toBe('the spec [optional] now');
      const bySource = findTextBySourcePosition(el(markup), anchor.exact, anchor.start, anchor.end, undefined, defs);
      expect(bySource?.toString()).toBe('the spec [optional] now');
    });
  });

  it('widened anchor keeps the unselected text a suggestion prefill must preserve', () => {
    // CommentTooltip prefills a suggestion's replacement with this `exact`, so editing
    // "now" to "later" keeps the unselected "one " and the backticks.
    expect(anchorFor('Use `one two three` now.', 'two three now').exact).toBe('`one two three` now');
  });

  describe('bounds: whole-document parse with matches restricted to the selection bounds', () => {
    it('maps a selection whose bounds start inside a construct opened before them', () => {
      // CommentTooltip's bounds for a selection starting in the <code>: from the code
      // span to the paragraph end, which leaves the enclosing `**` opener outside.
      const src = 'Intro.\n\nUse **the `code` here** now.\n';
      const bounds = { start: src.indexOf('`code`'), end: src.indexOf('now.') + 'now.'.length };
      const hit = findExactOffsetInMarkdown(src, 'ode here now', bounds);
      expect(hit).not.toBeNull();
      expect(src.slice(hit!.start, hit!.end)).toBe('**the `code` here** now');
      expect(markdownToPlainText(src.slice(hit!.start, hit!.end))).toContain('ode here now');
    });

    it('does not extend a selection ending the last paragraph into the definitions after it', () => {
      const src = 'See [the spec][ref] now.\n\n[ref]: /url\n';
      const bounds = { start: 0, end: src.indexOf('\n\n') };
      const hit = findExactOffsetInMarkdown(src, 'spec now.', bounds);
      expect(hit).not.toBeNull();
      expect(src.slice(hit!.start, hit!.end)).toBe('[the spec][ref] now.');
    });

    it('clamps to the bounds without cutting a construct the selection ends inside', () => {
      const src = 'Run `verso commit`\n';
      const bounds = { start: 0, end: src.length - 1 };
      const hit = findExactOffsetInMarkdown(src, 'Run verso', bounds);
      expect(src.slice(hit!.start, hit!.end)).toBe('Run `verso commit`');
    });

    it('ignores occurrences outside the bounds', () => {
      const src = 'A *same* text.\n\nB *same* text.\n';
      const bounds = { start: src.indexOf('B'), end: src.length };
      const hit = findExactOffsetInMarkdown(src, 'ame text', bounds);
      expect(hit).not.toBeNull();
      expect(hit!.start).toBe(src.lastIndexOf('*same*'));
      expect(findExactOffsetInMarkdown(src, 'ame text')).toBeNull();
    });
  });

  it('selection wholly inside a code span is left as-is', () => {
    const anchor = anchorFor('Use `one two three` here.', 'two thr');
    expect(anchor.exact).toBe('two thr');
  });

  it('selection starting inside a code span after an emoji uses USV offsets', () => {
    const source = '😀 then `.verso` store next.';
    const anchor = anchorFor(source, 'verso store');
    expect(anchor.exact).toBe('`.verso` store');
    // "😀" is one USV: "😀 then " is 7 USVs.
    expect(anchor.start).toBe(7);
    expect(anchor.end).toBe(7 + '`.verso` store'.length);
    expectResolvable(source, '<p>😀 then <code>.verso</code> store next.</p>', 'verso store', '`.verso` store');
  });

  it('selection starting inside emphasis after a combining character', () => {
    // "e\u0301" (e + combining acute) is two USVs and stays decomposed (no NFC here).
    const source = 'Cafe\u0301 has *fresh bread* daily.';
    const anchor = anchorFor(source, 'bread daily');
    expect(anchor.exact).toBe('*fresh bread* daily');
    expect(anchor.start).toBe(Array.from('Cafe\u0301 has ').length);
    expectResolvable(source, '<p>Cafe\u0301 has <em>fresh bread</em> daily.</p>', 'bread daily', '*fresh bread* daily');
  });
});

describe('buildAnchorUsv / buildAnchorFromUtf16', () => {
  it('uses USV offsets, not UTF-16 code units, across an astral character', () => {
    const content = '😀 hello world';
    // "😀" is one USV but two UTF-16 code units.
    const anchor = buildAnchorUsv(content, 'rev1', 2, 7);
    expect(anchor.exact).toBe('hello');
    expect(anchor.start).toBe(2);
    expect(anchor.end).toBe(7);
  });

  // The server must not look for that space in the canonicalized file, which hasn't got it.
  it('keeps a space at the end of the line as context', () => {
    const anchor = buildAnchorFromUtf16('Todo \n\nTodo list.\n', 'rev1', 0, 4);
    expect(anchor).toEqual({ rev: 'rev1', start: 0, end: 4, exact: 'Todo', prefix: '', suffix: ' ' });
  });

  it('converts UTF-16 offsets to USV offsets', () => {
    const content = '😀 hello world';
    // In UTF-16, "😀" occupies indices 0-1, so "hello" starts at UTF-16 index 3.
    const anchor = buildAnchorFromUtf16(content, 'rev1', 3, 8);
    expect(anchor.exact).toBe('hello');
    expect(anchor.start).toBe(2);
    expect(anchor.end).toBe(7);
  });

  it('caps prefix/suffix context at 64 USVs', () => {
    const longPrefix = 'a'.repeat(100);
    const longSuffix = 'b'.repeat(100);
    const content = `${longPrefix}TARGET${longSuffix}`;
    const start = Array.from(longPrefix).length;
    const end = start + 6;
    const anchor = buildAnchorUsv(content, 'rev1', start, end);
    expect(anchor.exact).toBe('TARGET');
    expect(Array.from(anchor.prefix).length).toBe(64);
    expect(Array.from(anchor.suffix).length).toBe(64);
    expect(anchor.prefix).toBe('a'.repeat(64));
    expect(anchor.suffix).toBe('b'.repeat(64));
  });

  it('does not let prefix cross a paragraph boundary', () => {
    const content = 'First paragraph text.\n\nSecond paragraph target.';
    const start = content.indexOf('target');
    const end = start + 'target'.length;
    const anchor = buildAnchorUsv(content, 'rev1', start, end);
    expect(anchor.exact).toBe('target');
    expect(anchor.prefix).toBe('Second paragraph ');
    expect(anchor.prefix).not.toContain('First');
  });

  it('does not let suffix cross a paragraph boundary', () => {
    const content = 'First target paragraph.\n\nSecond paragraph.';
    const start = content.indexOf('target');
    const end = start + 'target'.length;
    const anchor = buildAnchorUsv(content, 'rev1', start, end);
    expect(anchor.exact).toBe('target');
    expect(anchor.suffix).toBe(' paragraph.');
    expect(anchor.suffix).not.toContain('Second');
  });

  it('does not let prefix cross a heading boundary', () => {
    const content = '# Heading One\n\nBody target text.';
    const start = content.indexOf('target');
    const end = start + 'target'.length;
    const anchor = buildAnchorUsv(content, 'rev1', start, end);
    expect(anchor.prefix).toBe('Body ');
    expect(anchor.prefix).not.toContain('Heading');
  });

  it('does not let prefix cross a tight list item boundary', () => {
    const content = '- one two three\n- target four five\n';
    const start = content.indexOf('target');
    const end = start + 'target'.length;
    const anchor = buildAnchorUsv(content, 'rev1', start, end);
    expect(anchor.exact).toBe('target');
    expect(anchor.prefix).toBe('');
    expect(anchor.prefix).not.toContain('one');
  });

  it('does not clamp context at inline HTML within a paragraph', () => {
    const content = 'Some text with <span>inline html</span>target more paragraph text here.';
    const start = content.indexOf('target');
    const end = start + 'target'.length;
    const anchor = buildAnchorUsv(content, 'rev1', start, end);
    expect(anchor.exact).toBe('target');
    expect(anchor.prefix).toBe('Some text with <span>inline html</span>');
  });
});

describe('findTextInDom', () => {
  it('matches literal exact text (plain control case)', () => {
    const root = document.createElement('div');
    root.innerHTML = '<p>A plain line with no markdown at all for comparison.</p>';
    document.body.appendChild(root);

    const range = findTextInDom(root, 'A plain line with no markdown at all for comparison.');
    expect(range).not.toBeNull();
    expect(range?.toString()).toBe('A plain line with no markdown at all for comparison.');
  });

  it('falls back to rendered plain text when exact contains Markdown syntax', () => {
    const root = document.createElement('div');
    // Simulates the rendered DOM for source: "This sentence contains *emphasized* text and a `code span`."
    root.innerHTML =
      '<p>This sentence contains <em>emphasized</em> text and a <code>code span</code>.</p>';
    document.body.appendChild(root);

    const rawExact = 'This sentence contains *emphasized* text and a `code span`.';
    const range = findTextInDom(root, rawExact);
    expect(range).not.toBeNull();
    expect(range?.toString()).toBe('This sentence contains emphasized text and a code span.');
  });

  it('matches a source-sliced exact spanning an image against the DOM selection text', () => {
    const root = document.createElement('div');
    root.innerHTML = '<p>See <strong>this</strong> <img src="d.png" alt="diagram"> figure.</p>';
    document.body.appendChild(root);

    const range = findTextInDom(root, '**this** ![diagram](d.png) figure');
    expect(range).not.toBeNull();
    expect(range?.toString()).toBe('this  figure');
  });

  it('returns null when neither the literal nor rendered text is present', () => {
    const root = document.createElement('div');
    root.innerHTML = '<p>Unrelated content.</p>';
    document.body.appendChild(root);

    const range = findTextInDom(root, 'This sentence contains *emphasized* text.');
    expect(range).toBeNull();
  });

  it('disambiguates an ambiguous literal match via a raw Markdown-syntax suffix', () => {
    const root = document.createElement('div');
    // "click" appears twice; only the second occurrence is immediately followed by
    // rendered "now" (from an inline code span). exact matches literally on the first
    // pass, but disambiguation still needs the suffix rendered to plain text.
    root.innerHTML = '<p>click first, then click<code>now</code></p>';
    document.body.appendChild(root);

    const range = findTextInDom(root, 'click', undefined, '`now`');
    expect(range).not.toBeNull();
    expect(range?.toString()).toBe('click');
  });

  it('disambiguates via a Markdown delimiter that straddles the prefix/suffix boundary', () => {
    const root = document.createElement('div');
    // Raw source: "click here first, and somewhere else, Later, **click here** again."
    // The prefix ends in an opening "**" and the suffix begins with the matching closing
    // "**" — neither field is valid Markdown on its own, so it only resolves once prefix,
    // exact, and suffix are rendered together.
    root.innerHTML =
      '<p>click here first, and somewhere else, Later, <strong>click here</strong> again.</p>';
    document.body.appendChild(root);

    const range = findTextInDom(root, 'click here', 'Later, **', '** again.');
    expect(range).not.toBeNull();
    expect(range?.toString()).toBe('click here');
  });

  it('picks the correct occurrence when the joint-rendered text repeats the exact phrase', () => {
    const root = document.createElement('div');
    // Raw source: "click here first, and somewhere else, Later, **click here** again."
    // "click here" also occurs earlier, inside the raw prefix itself — a naive first-match
    // indexOf against the jointly-rendered prefix+exact+suffix string would slice the wrong
    // prefix/suffix pair here. The rendered text is unambiguous (only one <strong> match), so
    // this must still resolve to the correct occurrence rather than bail to null.
    root.innerHTML =
      '<p>click here first, and somewhere else, Later, <strong>click here</strong> again.</p>';
    document.body.appendChild(root);

    const range = findTextInDom(root, 'click here', 'click here first, and somewhere else, Later, **', '** again.');
    expect(range).not.toBeNull();
    expect(range?.toString()).toBe('click here');
  });

  it('treats a joint-render prefix that resolves to empty as a valid disambiguation signal', () => {
    const root = document.createElement('div');
    // Raw source for the intended target: "# Title END" — an ATX heading marker that
    // disappears entirely once rendered, so the correctly-resolved prefix is "" (not "no
    // signal"). A decoy occurrence of "Title" elsewhere in the DOM is literally preceded by
    // "# " as plain text, which satisfies the raw prefix variant and would wrongly become the
    // sole prefix-narrowed candidate if the empty joint-render prefix were dropped instead of
    // treated as "resolved to nothing" — excluding the real target and leaving no candidate
    // whose suffix matches, so the match would incorrectly fail (return null).
    root.innerHTML = '<p>See # Title example. </p><h1>Title</h1><p> END</p>';
    document.body.appendChild(root);

    const range = findTextInDom(root, 'Title', '# ', ' END');
    expect(range).not.toBeNull();
    expect(range?.toString()).toBe('Title');
  });

  it('matches a short single-line anchor (control case)', () => {
    const root = el('<p data-source-start="0" data-source-end="26">a org/some-repo-name token</p>');
    const range = findTextInDom(root, 'org/some-repo-name');
    expect(range?.toString()).toBe('org/some-repo-name');
  });

  it('matches an anchor whose exact text spans a hard line-wrap within one block', () => {
    // Simulates remark-rehype rendering a soft line-break as a literal "\n" text node,
    // while `exact` (captured from Selection.toString()) has the wrap collapsed to a space.
    const root = el('<p>Wins cluster on the mature, well-federated <em>operational</em>\nsurfaces: Spinnaker / deploy.</p>');
    const range = findTextInDom(root, 'well-federated operational surfaces: Spinnaker');
    expect(range?.toString().replace(/\s+/g, ' ')).toBe('well-federated operational\nsurfaces: Spinnaker'.replace(/\s+/g, ' '));
  });

  it('matches an anchor that crosses two list items (no separator in DOM text)', () => {
    // Synthetic edge case with zero characters between list items
    // (`</li><li>`), while a browser selection spanning both renders a "\n".
    // (rehype-stringify actually emits a whitespace text node between list
    // items — see the `wrapRange` list-item test below — but this fixture
    // covers the case where none is present, e.g. from other renderers.)
    const root = el('<ul><li>no type at all;</li><li>fully dynamic.</li></ul>');
    const range = findTextInDom(root, 'no type at all;\nfully dynamic.');
    expect(range?.toString()).toBe('no type at all;fully dynamic.');
  });

  it('Case C: matches a raw two-item list slice with zero inline syntax', () => {
    const root = el('<ul><li>Item A</li><li>Item B</li></ul>');
    document.body.appendChild(root);
    // Raw source slice for both items, including the second item's leading "- ".
    const range = findTextInDom(root, '- Item A\n- Item B');
    expect(range).not.toBeNull();
    expect(range?.toString().replace(/\s+/g, ' ')).toBe('Item AItem B'.replace(/\s+/g, ' '));
  });

  it('Case B: matches a raw slice spanning a paragraph and the first list item', () => {
    const root = el('<p>Para one:</p><ul><li>Item A</li><li>Item B</li></ul>');
    document.body.appendChild(root);
    const range = findTextInDom(root, 'Para one:\n\n- Item A');
    expect(range).not.toBeNull();
    expect(range?.toString()).toBe('Para one:Item A');
  });

  it('Case A: matches a raw slice spanning a paragraph, a list, and a trailing paragraph', () => {
    const root = el('<p>Para one:</p><ul><li>Item A</li><li>Item B</li></ul><p>Para two.</p>');
    document.body.appendChild(root);
    const range = findTextInDom(root, 'Para one:\n\n- Item A\n- Item B\n\nPara two.');
    expect(range).not.toBeNull();
    expect(range?.toString()).toBe('Para one:Item AItem BPara two.');
  });

  it('does not mis-anchor when the block-aware render of exact also occurs verbatim elsewhere', () => {
    const root = el(
      '<p>Unrelated: Item A Item B decoy.</p>' +
        '<p>lead-in text</p><ul><li>Item A</li><li>Item B</li></ul><p>trailer text</p>',
    );
    document.body.appendChild(root);
    // "- Item A\n- Item B" renders to "Item A Item B", which also occurs verbatim in the
    // decoy paragraph above — prefix/suffix must pick the real (list) occurrence.
    const range = findTextInDom(root, '- Item A\n- Item B', 'lead-in text ', ' trailer text');
    expect(range).not.toBeNull();
    expect(range?.toString()).toBe('Item AItem B');

    // With a suffix that matches neither occurrence, must return null rather than guess.
    const noMatch = findTextInDom(root, '- Item A\n- Item B', 'lead-in text ', 'nonexistent suffix');
    expect(noMatch).toBeNull();
  });

  it('does not mis-anchor a stale annotation onto a decoy once its original blocks are gone', () => {
    // Simulates the list this anchor originally pointed at having been edited away,
    // leaving only an unrelated paragraph that happens to contain the same rendered
    // words. The rendered fallback is now unique in the DOM, but the anchor's own
    // stored prefix/suffix context (from when the list still existed) doesn't match
    // this paragraph's surroundings — that mismatch must still block the match.
    const root = el('<p>Unrelated: Item A Item B decoy.</p>');
    document.body.appendChild(root);

    const range = findTextInDom(root, '- Item A\n- Item B', 'lead-in text ', ' trailer text');
    expect(range).toBeNull();
  });

  it('prefers the legacy collapsed-render candidate over the new raw-render candidate when both match and neither has context to back it', () => {
    // The raw-render candidate ("Item A Item B", no dash) matches only the decoy. The
    // legacy collapsed-render candidate ("Item A - Item B", dash retained since it's
    // rendered as a single line) matches only the real target. With no prefix/suffix to
    // decide between them, the new raw candidate must not silently win over the legacy one
    // that anchors have always resolved against.
    const root = el('<p>Decoy: unrelated Item A Item B here.</p><p>Item A - Item B</p>');
    document.body.appendChild(root);

    const range = findTextInDom(root, '- Item A\n- Item B');
    expect(range).not.toBeNull();
    expect(range?.toString()).toBe('Item A - Item B');
  });
});

describe('findTextBySourcePosition', () => {
  it('falls back to rendered plain text within the scoped block', () => {
    const root = document.createElement('div');
    root.innerHTML =
      '<p data-source-start="0" data-source-end="60">This sentence contains <em>emphasized</em> text and a <code>code span</code>.</p>';
    document.body.appendChild(root);

    const sourceIndex = buildSourceElementIndex(root);
    const rawExact = 'This sentence contains *emphasized* text and a `code span`.';
    const range = findTextBySourcePosition(root, rawExact, 0, 60, sourceIndex);
    expect(range).not.toBeNull();
    expect(range?.toString()).toBe('This sentence contains emphasized text and a code span.');
  });

  it('does not guess when the rendered fallback is ambiguous (multiple occurrences)', () => {
    const root = document.createElement('div');
    // "click here" appears twice in the rendered text — the fallback should not pick
    // one via the raw-offset-distance heuristic (which is only a sound approximation
    // when the exact text wasn't rendered-fallback-substituted).
    root.innerHTML =
      '<p data-source-start="0" data-source-end="100">click here first, and then somewhere else click here again.</p>';
    document.body.appendChild(root);

    const sourceIndex = buildSourceElementIndex(root);
    const rawExact = '*click* here'; // literal miss (asterisks); renders to ambiguous "click here"
    const range = findTextBySourcePosition(root, rawExact, 10, 22, sourceIndex);
    // Ambiguous after the rendered-fallback substitution — must not silently return a range
    // for a possibly-wrong occurrence; the caller falls through to findTextInDom instead.
    expect(range).toBeNull();
  });

  it('matches a hard-wrapped multi-line anchor scoped to a source-positioned block', () => {
    const root = el(
      '<p data-source-start="0" data-source-end="80">Wins cluster on the mature, well-federated operational\nsurfaces: Spinnaker / deploy.</p>',
    );
    const sourceIndex = buildSourceElementIndex(root);
    const range = findTextBySourcePosition(
      root,
      'well-federated operational surfaces: Spinnaker',
      10,
      60,
      sourceIndex,
    );
    expect(range).not.toBeNull();
    expect(range?.toString().replace(/\s+/g, ' ')).toBe('well-federated operational surfaces: Spinnaker');
  });

  it('returns null when no source-positioned element brackets the anchor', () => {
    const root = el('<p>no source position attributes here</p>');
    const range = findTextBySourcePosition(root, 'no source position', 0, 10);
    expect(range).toBeNull();
  });

  it('Case C: resolves via the bracketing <ul> when exact spans both list items', () => {
    const root = el(
      '<ul data-source-start="352" data-source-end="496">' +
        '<li data-source-start="352" data-source-end="419">Item A</li>' +
        '<li data-source-start="420" data-source-end="496">Item B</li>' +
        '</ul>',
    );
    const sourceIndex = buildSourceElementIndex(root);
    const range = findTextBySourcePosition(root, '- Item A\n- Item B', 354, 496, sourceIndex);
    expect(range).not.toBeNull();
    expect(range?.toString()).toBe('Item AItem B');
  });

  it('picks the repeated cross-block occurrence named by the source offsets', () => {
    // Source: "A\n\nB\n\nA\n\nB\n". The anchor is the second "A\n\nB" (start 6, end 10)
    // with empty prefix/suffix, so text matching alone would pick the first pair.
    const root = el(
      '<p data-source-start="0" data-source-end="1">A</p>' +
        '<p data-source-start="3" data-source-end="4">B</p>' +
        '<p data-source-start="6" data-source-end="7">A</p>' +
        '<p data-source-start="9" data-source-end="10">B</p>',
    );
    document.body.appendChild(root);
    const paras = root.querySelectorAll('p');
    const sourceIndex = buildSourceElementIndex(root);
    for (const [exact, start, end, first, last] of [
      ['A\n\nB', 6, 10, 2, 3],
      ['A\n\nB', 0, 4, 0, 1],
      ['B\n\nA', 3, 7, 1, 2],
    ] as const) {
      const range = findTextBySourcePosition(root, exact, start, end, sourceIndex);
      expect(range, `${start}-${end}`).not.toBeNull();
      expect(paras[first].contains(range!.startContainer)).toBe(true);
      expect(paras[last].contains(range!.endContainer)).toBe(true);
    }
    root.remove();
  });

  it('returns null for a cross-block anchor whose text is not at its source position', () => {
    const root = el(
      '<p data-source-start="0" data-source-end="1">A</p>' +
        '<p data-source-start="3" data-source-end="4">B</p>' +
        '<p data-source-start="6" data-source-end="7">C</p>',
    );
    const sourceIndex = buildSourceElementIndex(root);
    // "A B" exists, but not starting in the block at offset 3
    expect(findTextBySourcePosition(root, 'A\n\nB', 3, 7, sourceIndex)).toBeNull();
  });

  it('Case A: resolves a 3-block span via the blocks holding its start and end', () => {
    const root = el(
      '<p data-source-start="0" data-source-end="10">Para one:</p>' +
        '<ul data-source-start="12" data-source-end="40">' +
        '<li data-source-start="12" data-source-end="20">Item A</li>' +
        '<li data-source-start="21" data-source-end="30">Item B</li>' +
        '</ul>' +
        '<p data-source-start="41" data-source-end="52">Para two.</p>',
    );
    const sourceIndex = buildSourceElementIndex(root);
    const range = findTextBySourcePosition(
      root,
      'Para one:\n\n- Item A\n- Item B\n\nPara two.',
      0,
      52,
      sourceIndex,
    );
    expect(range?.toString()).toBe('Para one:Item AItem BPara two.');
  });
});

describe('buildTextIndex', () => {
  it('collapses interior whitespace runs (including newlines) in normalizedText', () => {
    const root = el('<p>foo\nbar   baz</p>');
    const idx = buildTextIndex(root);
    expect(idx.normalizedText).toBe('foo bar baz');
    // Raw fullText is untouched — DocumentView reads this directly to build new anchors.
    expect(idx.fullText).toBe('foo\nbar   baz');
  });

  it('inserts a separator between adjacent block elements with no DOM whitespace', () => {
    const root = el('<ul><li>one</li><li>two</li></ul>');
    const idx = buildTextIndex(root);
    expect(idx.fullText).toBe('onetwo');
    expect(idx.normalizedText).toBe('one two');
  });

  it('inserts a separator at both boundaries of a paragraph/list/paragraph run', () => {
    const root = el('<p>Para one:</p><ul><li>Item A</li><li>Item B</li></ul><p>Para two.</p>');
    const idx = buildTextIndex(root);
    expect(idx.fullText).toBe('Para one:Item AItem BPara two.');
    expect(idx.normalizedText).toBe('Para one: Item A Item B Para two.');
  });
});

describe('wrapRange', () => {
  function makeMark(): HTMLElement {
    const mark = document.createElement('mark');
    mark.className = 'test-hl';
    return mark;
  }

  it('wraps a range that fully covers a leading inline element in one mark', () => {
    const root = el('<p><code>@oneOf</code> is stripped from the schema.</p>');
    document.body.appendChild(root);
    const range = findTextInDom(root, '@oneOf is stripped from the schema.')!;

    const marks = wrapRange(range, makeMark);

    expect(marks.length).toBe(1);
    expect(marks[0].textContent).toBe('@oneOf is stripped from the schema.');
    // The code element is wrapped whole, not split, and stays intact.
    expect(root.innerHTML).toBe('<p><mark class="test-hl"><code>@oneOf</code> is stripped from the schema.</mark></p>');
  });

  it('wraps a range that fully covers a trailing inline element in one mark', () => {
    const root = el('<p>See the file <code>composed.graphqls</code></p>');
    document.body.appendChild(root);
    const range = findTextInDom(root, 'See the file composed.graphqls')!;

    const marks = wrapRange(range, makeMark);

    expect(marks.length).toBe(1);
    expect(marks[0].textContent).toBe('See the file composed.graphqls');
  });

  it('wraps a range spanning several fully covered inline elements in one mark', () => {
    const root = el('<p><code>@oneOf</code> is stripped; see <code>composed.graphqls</code> too.</p>');
    document.body.appendChild(root);
    const range = findTextInDom(root, '@oneOf is stripped; see composed.graphqls too.')!;

    const marks = wrapRange(range, makeMark);

    expect(marks.length).toBe(1);
    expect(marks[0].textContent).toBe('@oneOf is stripped; see composed.graphqls too.');
    expect(marks[0].querySelectorAll('code').length).toBe(2);
  });

  it('produces exactly one mark for a range fully inside a single text node (control case)', () => {
    const root = el('<p>Warming the enclosure to <code>31C</code> is step one.</p>');
    document.body.appendChild(root);
    const range = findTextInDom(root, 'Warming the enclosure to')!;

    const marks = wrapRange(range, makeMark);

    expect(marks.length).toBe(1);
    expect(marks[0].textContent).toBe('Warming the enclosure to');
  });

  it('wraps a range with inline code in the middle as one continuous mark, spaces included', () => {
    const root = el('<p>plus a content-addressed <code>.verso</code> store next to it.</p>');
    document.body.appendChild(root);
    const range = findTextInDom(root, 'content-addressed .verso store next to it.')!;

    const marks = wrapRange(range, makeMark);

    expect(marks.length).toBe(1);
    expect(root.innerHTML).toBe(
      '<p>plus a <mark class="test-hl">content-addressed <code>.verso</code> store next to it.</mark></p>',
    );
  });

  it('bridges whitespace-only text between two fully covered inline elements', () => {
    const root = el('<p>x <strong>bold</strong> <em>italic</em> y</p>');
    document.body.appendChild(root);
    const range = findTextInDom(root, 'bold italic')!;

    const marks = wrapRange(range, makeMark);

    expect(marks.length).toBe(1);
    expect(root.innerHTML).toBe('<p>x <mark class="test-hl"><strong>bold</strong> <em>italic</em></mark> y</p>');
  });

  it('lifts through nested inline elements when all of their text is covered', () => {
    const root = el('<p>see <strong><a href="#x">the link</a></strong> here</p>');
    document.body.appendChild(root);
    const range = findTextInDom(root, 'see the link here')!;

    const marks = wrapRange(range, makeMark);

    expect(marks.length).toBe(1);
    expect(marks[0].firstElementChild?.tagName).toBe('STRONG');
  });

  it('keeps a fully covered code block\'s <code> as the direct child of <pre>', () => {
    const root = el('<pre><code class="language-mermaid">graph TD; A--&gt;B</code></pre>');
    document.body.appendChild(root);
    const range = findTextInDom(root, 'graph TD; A-->B')!;

    const marks = wrapRange(range, makeMark);

    expect(marks.length).toBe(1);
    expect(root.querySelector('pre > code.language-mermaid')).not.toBeNull();
    expect(marks[0].parentElement?.tagName).toBe('CODE');
  });

  it('rejoins a blank boundary piece that is split off but not wrapped', () => {
    const root = el('<p>plus a <code>.verso</code> store</p>');
    document.body.appendChild(root);
    const p = root.querySelector('p')!;
    const range = document.createRange();
    // Start on the space before the code span, so that piece is blank and dropped.
    range.setStart(p.firstChild!, 'plus a'.length);
    range.setEnd(p.lastChild!, ' store'.length);

    const marks = wrapRange(range, makeMark);

    expect(marks.length).toBe(1);
    expect(marks[0].textContent).toBe('.verso store');
    expect(p.firstChild?.nodeType).toBe(Node.TEXT_NODE);
    expect((p.firstChild as Text).data).toBe('plus a ');
  });

  it('does not lift a link whose image is outside the range', () => {
    const root = el('<p>see <a href="#x"><img src="x.png">caption</a> end</p>');
    document.body.appendChild(root);
    const range = findTextInDom(root, 'caption')!;

    const marks = wrapRange(range, makeMark);

    expect(marks.length).toBe(1);
    expect(marks[0].parentElement?.tagName).toBe('A');
    expect(marks[0].querySelector('img')).toBeNull();
  });

  it('lifts a link when the range covers both its image and its text', () => {
    const root = el('<p>see <a href="#x"><img src="x.png">caption</a> end</p>');
    document.body.appendChild(root);
    const p = root.querySelector('p')!;
    const range = document.createRange();
    range.setStart(p.firstChild!, 0);
    range.setEnd(p.lastChild!, ' end'.length);

    const marks = wrapRange(range, makeMark);

    expect(marks.length).toBe(1);
    expect(marks[0].querySelector('a > img')).not.toBeNull();
  });

  it('wraps only the covered part when the range starts inside an inline element', () => {
    const root = el('<p><code>abc.def</code> then text.</p>');
    document.body.appendChild(root);
    const range = document.createRange();
    range.setStart(root.querySelector('code')!.firstChild!, 'abc.'.length);
    range.setEnd(root.querySelector('p')!.lastChild!, ' then'.length);

    const marks = wrapRange(range, makeMark);

    // The code element is only partly covered, so its piece gets its own mark
    // inside it and the code element is not lifted.
    expect(marks.length).toBe(2);
    expect(marks.map(m => m.textContent).join('')).toBe('def then');
    expect(root.querySelector('code')?.textContent).toBe('abc.def');
    expect(marks[0].parentElement?.tagName).toBe('CODE');
  });

  it('wraps a range crossing a paragraph boundary into one mark per paragraph', () => {
    // rehype-stringify emits a "\n" text node between sibling block elements
    // (`</p>\n<p>`) — the whitespace-skip must not drop the real paragraph text.
    const root = el('<p>First paragraph target.</p>\n<p>Second paragraph text.</p>');
    document.body.appendChild(root);
    const range = document.createRange();
    range.setStart(root.querySelector('p')!.firstChild!, 'First paragraph '.length);
    range.setEnd(root.querySelectorAll('p')[1]!.firstChild!, 'Second paragraph'.length);
    // Captured before wrapRange mutates the DOM, which shifts the live range. Includes
    // the inter-paragraph "\n" text node, which the whitespace-skip logic drops below.
    const expectedText = range.toString();
    expect(expectedText).toBe('target.\nSecond paragraph');

    const marks = wrapRange(range, makeMark);

    expect(marks.length).toBe(2);
    expect(marks.map(m => m.textContent).join('')).toBe(expectedText.replace('\n', ''));
  });

  it('drops a whitespace-only inter-item text node so no mark becomes a direct child of <ul>', () => {
    // rehype-stringify emits `<ul>\n<li>...</li>\n<li>...</li>\n</ul>` — the "\n"
    // between list items is a direct child of <ul>, not of either <li>.
    const root = el('<ul>\n<li>one two three</li>\n<li>four five six</li>\n</ul>');
    document.body.appendChild(root);
    const items = root.querySelectorAll('li');
    const range = document.createRange();
    range.setStart(items[0]!.firstChild!, 'one two '.length);
    range.setEnd(items[1]!.firstChild!, 'four'.length);

    const marks = wrapRange(range, makeMark);

    expect(marks.map(m => m.textContent).join('')).toBe('threefour');
    expect(root.querySelector('ul > mark')).toBeNull();
  });

  it('unwinds already-wrapped runs and rethrows if a later run fails to wrap', () => {
    const root = el('<p>First paragraph target.</p>\n<p>Second <code>31C</code> paragraph.</p>');
    document.body.appendChild(root);
    const originalHtml = root.innerHTML;
    const range = document.createRange();
    range.setStart(root.querySelector('p')!.firstChild!, 'First '.length);
    range.setEnd(root.querySelectorAll('p')[1]!.lastChild!, ' para'.length);

    let calls = 0;
    const failingMakeMark = () => {
      calls++;
      if (calls === 2) throw new Error('boom');
      return makeMark();
    };

    expect(() => wrapRange(range, failingMakeMark)).toThrow('boom');
    // The first run's mark should have been unwound along with the failed one,
    // and the split boundary text rejoined, restoring the original DOM.
    expect(root.querySelectorAll('mark.test-hl').length).toBe(0);
    expect(root.innerHTML).toBe(originalHtml);
    expect(root.querySelectorAll('p')[1]!.childNodes.length).toBe(3);
  });

  it('rejoins split boundary text if the first mark fails to wrap', () => {
    const root = el('<p>Warming the enclosure to 31C.</p>');
    document.body.appendChild(root);
    const range = findTextInDom(root, 'enclosure')!;

    expect(() => wrapRange(range, () => { throw new Error('boom'); })).toThrow('boom');
    expect(root.querySelector('p')!.childNodes.length).toBe(1);
  });
});

describe('scrollToAndHighlight kept marks', () => {
  function setup() {
    document.body.innerHTML = '<p id="p">hello world</p>';
    const text = document.getElementById('p')!.firstChild!;
    const range = document.createRange();
    range.setStart(text, 0);
    range.setEnd(text, 5);
    Element.prototype.scrollIntoView = vi.fn();
    return range;
  }

  afterEach(() => vi.useRealTimers());

  it('returns its marks and removes them after the flash', () => {
    vi.useFakeTimers();
    const marks = scrollToAndHighlight(setup());
    expect(marks).toHaveLength(1);
    expect(marks[0].className).toBe('anchor-hl');
    vi.advanceTimersByTime(2500);
    expect(document.querySelector('mark')).toBeNull();
    expect(document.getElementById('p')!.textContent).toBe('hello world');
  });

  it('keeps a data-keep mark as an unstyled anchor until released', () => {
    vi.useFakeTimers();
    const marks = scrollToAndHighlight(setup());
    marks[0].dataset.keep = '';
    vi.advanceTimersByTime(2500);
    expect(marks[0].isConnected).toBe(true);
    expect(marks[0].className).toBe('thread-anchor');
    releaseKeptMarks(marks);
    expect(document.querySelector('mark')).toBeNull();
    expect(document.getElementById('p')!.textContent).toBe('hello world');
  });

  it('lets a mark released during the flash be removed when it ends', () => {
    vi.useFakeTimers();
    const marks = scrollToAndHighlight(setup());
    marks[0].dataset.keep = '';
    releaseKeptMarks(marks);
    expect(marks[0].isConnected).toBe(true);
    vi.advanceTimersByTime(2500);
    expect(document.querySelector('mark')).toBeNull();
  });
});

describe('buildAnchorsFromUtf16', () => {
  it('builds the same anchors as one call per range', () => {
    const doc = '# 🧳 Trip\n\n- [ ] 🧦 socks\n- [x] shoes 👟\n\nA closing 😀 paragraph.\n';
    const ranges: Array<[number, number]> = [
      [doc.indexOf('[ ]') + 1, doc.indexOf('[ ]') + 2],
      [doc.indexOf('[x]') + 1, doc.indexOf('[x]') + 2],
      [0, 1],
      [doc.indexOf('😀'), doc.length],
      [doc.indexOf('🧦') + 1, doc.indexOf('🧦') + 1],
    ];
    expect(buildAnchorsFromUtf16(doc, 'rev1', ranges))
      .toEqual(ranges.map(([start, end]) => buildAnchorFromUtf16(doc, 'rev1', start, end)));
  });
});

describe('anchorAfterCommit', () => {
  const text = '😀 Intro.\n\nCost: 10.\n\nCost: 10.\n';
  const second = (content: string) => {
    const at = content.lastIndexOf('10');
    return buildAnchorFromUtf16(content, 'old', at, at + 2);
  };

  it('names the new revision when the text is the same', () => {
    expect(anchorAfterCommit(second(text), text, text, 'new')).toEqual({ ...second(text), rev: 'new' });
  });

  it('moves the offsets when the commit changed line endings', () => {
    const shown = '\uFEFF' + text.replace(/\n/g, '\r\n');
    expect(anchorAfterCommit(second(shown), shown, text, 'new')).toEqual({ ...second(text), rev: 'new' });
  });

  it('is null when the document has other text', () => {
    expect(anchorAfterCommit(second(text), text, `New.\n\n${text}`, 'new')).toBeNull();
  });
});
