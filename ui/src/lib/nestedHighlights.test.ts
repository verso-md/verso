import { beforeEach, describe, expect, it } from 'vitest';
import { enclosingHighlights, highlightAriaLabel, highlightFinder, highlightFragments, highlightIds, highlightLinkLabel, highlightNear, innermostHighlight, keepingHighlightFocus, makeHighlightFocusable, mergeStackedStops, stackedStop, textOffsetIn, unmergeStackedStops } from './nestedHighlights';

let root: HTMLElement;

beforeEach(() => {
  document.body.innerHTML = `
    <article class="prose">
      <p>
        <mark class="comment-hl" id="outer" data-comment-ids="c1,c2">
          Some <strong><mark class="suggestion-hl" id="inner" data-suggestion-id="s1" data-status="pending">nested words</mark></strong> here
        </mark>
        <mark class="suggestion-hl" id="solo" data-status="not_applicable">alone</mark>
        <span id="plain">plain</span>
      </p>
    </article>`;
  root = document.querySelector('.prose')!;
});

const byId = (id: string) => document.getElementById(id)!;

describe('innermostHighlight', () => {
  it('resolves a text node inside nested marks to the innermost mark', () => {
    expect(innermostHighlight(byId('inner').firstChild)).toBe(byId('inner'));
  });

  it('resolves outer-only text to the outer mark', () => {
    expect(innermostHighlight(byId('outer').firstChild)).toBe(byId('outer'));
  });

  it('returns null outside any highlight', () => {
    expect(innermostHighlight(byId('plain'))).toBeNull();
    expect(innermostHighlight(null)).toBeNull();
  });
});

describe('enclosingHighlights', () => {
  it('lists enclosing marks, skipping non-mark wrappers', () => {
    expect(enclosingHighlights(byId('inner'), root)).toEqual([byId('outer')]);
  });

  it('is empty for a non-nested mark', () => {
    expect(enclosingHighlights(byId('outer'), root)).toEqual([]);
    expect(enclosingHighlights(byId('solo'), root)).toEqual([]);
  });
});

describe('highlightLinkLabel', () => {
  it('counts comments in a grouped mark', () => {
    expect(highlightLinkLabel(byId('outer'))).toBe('2 comments');
  });

  it('names suggestions and non-pending status', () => {
    expect(highlightLinkLabel(byId('inner'))).toBe('1 suggested edit');
    expect(highlightLinkLabel(byId('solo'))).toBe('1 suggested edit (not applicable)');
  });

  it('prefers the mark tooltip, which names the author', () => {
    byId('outer').title = 'Comment by Alice';
    expect(highlightLinkLabel(byId('outer'))).toBe('Comment by Alice');
  });
});

describe('highlightFinder', () => {
  it('finds the same highlight after its mark is replaced', () => {
    const outer = highlightFinder(byId('outer'));
    const inner = highlightFinder(byId('inner'));
    root.innerHTML = root.innerHTML; // re-render: every mark is a new element
    expect(outer(root)?.id).toBe('outer');
    expect(inner(root)?.id).toBe('inner');
  });

  it('still finds a comment group after another comment joins it', () => {
    const outer = highlightFinder(byId('outer'));
    byId('outer').dataset.commentIds = 'c1,c2,c3';
    expect(outer(root)?.id).toBe('outer');
  });

  it('still finds a comment group after one of its comments is resolved', () => {
    const outer = highlightFinder(byId('outer'));
    byId('outer').dataset.commentIds = 'c2';
    expect(outer(root)?.id).toBe('outer');
  });

  it('returns null once the highlight is gone', () => {
    const inner = highlightFinder(byId('inner'));
    byId('inner').remove();
    expect(inner(root)).toBeNull();
  });
});

describe('makeHighlightFocusable', () => {
  it('makes a single mark a tab stop with the button role', () => {
    const mark = document.getElementById('solo')!;
    makeHighlightFocusable([mark]);
    expect(mark.getAttribute('role')).toBe('button');
    expect(mark.getAttribute('aria-haspopup')).toBe('dialog');
    expect(mark.tabIndex).toBe(0);
    mark.focus();
    expect(document.activeElement).toBe(mark);
  });

  it('gives a split highlight one tab stop, at its first mark', () => {
    const a = document.createElement('mark');
    const b = document.createElement('mark');
    root.append(a, b);
    makeHighlightFocusable([a, b]);
    expect(a.tabIndex).toBe(0);
    expect(b.getAttribute('tabindex')).toBe('-1');
    expect(b.hasAttribute('role')).toBe(false);
    b.focus();
    expect(document.activeElement).toBe(b);
  });
});

describe('keepingHighlightFocus', () => {
  // Stand-in for a highlight pass: unwrap every mark, then wrap the same text again.
  function rewrap() {
    for (const old of Array.from(root.querySelectorAll<HTMLElement>('mark'))) {
      const fresh = old.cloneNode(false) as HTMLElement;
      old.replaceWith(fresh);
      while (old.firstChild) fresh.appendChild(old.firstChild);
    }
  }

  it('moves focus to the rewrapped mark of the focused highlight', () => {
    const solo = document.getElementById('solo')!;
    solo.dataset.suggestionId = 's2';
    solo.tabIndex = 0;
    solo.focus();
    keepingHighlightFocus(root, rewrap);
    const now = document.activeElement as HTMLElement;
    expect(now).not.toBe(solo);
    expect(now.dataset.suggestionId).toBe('s2');
  });

  it('finds a comment highlight by any of its ids', () => {
    const outer = document.getElementById('outer')!;
    outer.tabIndex = 0;
    outer.focus();
    keepingHighlightFocus(root, () => {
      rewrap();
      root.querySelector<HTMLElement>('mark.comment-hl')!.dataset.commentIds = 'c2,c3';
    });
    expect((document.activeElement as HTMLElement).classList.contains('comment-hl')).toBe(true);
  });

  it('leaves focus alone when no highlight had it', () => {
    const button = document.createElement('button');
    document.body.append(button);
    button.focus();
    keepingHighlightFocus(root, rewrap);
    expect(document.activeElement).toBe(button);
  });

  it('does not take focus back from where the redraw put it', () => {
    const outer = document.getElementById('outer')!;
    outer.tabIndex = 0;
    outer.focus();
    const button = document.createElement('button');
    document.body.append(button);
    keepingHighlightFocus(root, () => {
      rewrap();
      button.focus();
    });
    expect(document.activeElement).toBe(button);
  });
});

describe('highlightNear', () => {
  beforeEach(() => {
    document.body.innerHTML = `<article class="prose"><p>aaa <mark class="comment-hl" id="h1" tabindex="0">bbb</mark> ccc <mark class="suggestion-hl" id="h2" tabindex="0">ddd</mark> eee <mark class="suggestion-hl" id="frag" tabindex="-1">fff</mark></p></article>`;
    root = document.querySelector('.prose')!;
  });

  it('measures text offsets', () => {
    expect(textOffsetIn(root, document.getElementById('h1')!)).toBe(4);
    expect(textOffsetIn(root, document.getElementById('h2')!)).toBe(12);
  });

  it('picks the first tab stop at or after the offset', () => {
    expect(highlightNear(root, 0)?.id).toBe('h1');
    expect(highlightNear(root, 4)?.id).toBe('h1');
    expect(highlightNear(root, 7)?.id).toBe('h2');
    expect(highlightNear(root, 8)?.id).toBe('h2');
    // Inside "bbb": h1 still covers it.
    expect(highlightNear(root, 5)?.id).toBe('h1');
  });

  it('falls back to the last tab stop before, skipping non-stop fragments', () => {
    expect(highlightNear(root, 13)?.id).toBe('h2');
  });

  it('prefers a highlight still covering the offset', () => {
    root.innerHTML = '<p>aa <mark class="comment-hl" id="outer" tabindex="0">bb cc dd</mark> ee <mark class="suggestion-hl" id="later" tabindex="0">ff</mark></p>';
    // A nested suggestion over "cc" (offset 6) was removed; the comment around it remains.
    expect(highlightNear(root, 6)?.id).toBe('outer');
  });

  it('finds the enclosing highlight from a later fragment, as its tab stop', () => {
    root.innerHTML = `
      <p><mark class="comment-hl" id="first" data-comment-ids="c9" tabindex="0">one</mark></p>
      <p><mark class="comment-hl" id="cont" data-comment-ids="c9" tabindex="-1">two three</mark></p>
      <p><mark class="suggestion-hl" id="unrelated" data-suggestion-id="s9" tabindex="0">four</mark></p>`;
    // A nested suggestion over "three" in the second paragraph was removed.
    const offset = textOffsetIn(root, document.getElementById('cont')!) + 4;
    expect(highlightNear(root, offset)?.id).toBe('first');
  });

  it('skips a later fragment of a highlight that does not cover the place', () => {
    root.innerHTML = `
      <p>aa <mark class="comment-hl" id="first" data-comment-ids="c8" tabindex="0">one</mark> bb</p>
      <p><mark class="comment-hl" id="cont" data-comment-ids="c8" tabindex="-1">two</mark> <mark class="suggestion-hl" id="next" tabindex="0">x</mark></p>`;
    // In " bb", between the two fragments.
    const offset = textOffsetIn(root, document.getElementById('first')!) + 'one b'.length;
    expect(highlightNear(root, offset)?.id).toBe('next');
  });

  it('returns null with no highlights', () => {
    root.innerHTML = '<p>plain</p>';
    expect(highlightNear(root, 0)).toBeNull();
  });
});

describe('highlightAriaLabel', () => {
  it('puts the kind before the text', () => {
    expect(highlightAriaLabel('Comment by Alice', '  some\n words ')).toBe('Comment by Alice: some words');
  });

  it('cuts a long passage at a word', () => {
    const text = 'word '.repeat(60);
    const label = highlightAriaLabel('Suggested edit by Bob', text, 20);
    expect(label).toBe('Suggested edit by Bob: word word word word…');
  });

  it('keeps a short passage whole', () => {
    expect(highlightAriaLabel('Comment by Ann', 'short text', 20)).toBe('Comment by Ann: short text');
  });
});

describe('highlightIds', () => {
  it('reads comment and suggestion ids', () => {
    document.body.innerHTML = `<mark class="comment-hl" id="c" data-comment-ids="c1,c2"></mark><mark class="suggestion-hl" id="s" data-suggestion-id="s1"></mark>`;
    expect(highlightIds(document.getElementById('c')!)).toEqual(['c1', 'c2']);
    expect(highlightIds(document.getElementById('s')!)).toEqual(['s1']);
  });
});

describe('highlightFragments', () => {
  it('collects every mark of a split highlight, in order', () => {
    document.body.innerHTML = `<article>
      <p><mark class="comment-hl" id="c1" data-comment-ids="a,b">one</mark></p>
      <p><mark class="comment-hl" id="c2" data-comment-ids="a,b">two</mark> <mark class="comment-hl" id="other" data-comment-ids="a">x</mark></p>
      <p><mark class="suggestion-hl" id="s1" data-suggestion-id="s">three</mark><code>c</code><mark class="suggestion-hl" id="s2" data-suggestion-id="s">four</mark></p>
    </article>`;
    const root = document.querySelector('article')!;
    expect(highlightFragments(root, document.getElementById('c1')!).map(m => m.id)).toEqual(['c1', 'c2']);
    expect(highlightFragments(root, document.getElementById('s1')!).map(m => m.id)).toEqual(['s1', 's2']);
  });
});

describe('mergeStackedStops', () => {
  function stacked() {
    root.innerHTML = `<p>Before <mark class="comment-hl" id="c" data-comment-ids="c1" title="Comment by Alice"><mark class="suggestion-hl" id="s" data-suggestion-id="s1" title="Suggested edit by Bob">same words</mark></mark> after</p>`;
    const c = byId('c');
    const s = byId('s');
    makeHighlightFocusable([c]);
    makeHighlightFocusable([s]);
    c.setAttribute('aria-label', 'Comment by Alice: same words');
    s.setAttribute('aria-label', 'Suggested edit by Bob: same words');
    return { c, s };
  }

  it('leaves one tab stop, the innermost, naming both', () => {
    const { c, s } = stacked();
    mergeStackedStops(root);
    expect(s.tabIndex).toBe(0);
    expect(s.getAttribute('role')).toBe('button');
    expect(s.getAttribute('aria-label')).toBe('Suggested edit by Bob; also Comment by Alice: same words');
    expect(c.tabIndex).toBe(-1);
    expect(c.hasAttribute('role')).toBe(false);
    expect(c.hasAttribute('aria-label')).toBe(false);
    expect(root.querySelectorAll('[tabindex="0"]')).toHaveLength(1);
  });

  it('keeps both stops when the inner mark covers only part of the text', () => {
    mergeStackedStops(root);
    expect(byId('outer').hasAttribute('data-stacked')).toBe(false);
    makeHighlightFocusable([byId('outer')]);
    makeHighlightFocusable([byId('inner')]);
    mergeStackedStops(root);
    expect(byId('outer').tabIndex).toBe(0);
    expect(byId('inner').tabIndex).toBe(0);
  });

  it('merges split highlights that cover the same text', () => {
    root.innerHTML = `<p><mark class="comment-hl" id="c1" data-comment-ids="c1" title="Comment"><mark class="suggestion-hl" id="s1" data-suggestion-id="s1" title="Suggestion">see </mark></mark><a href="#x"><mark class="comment-hl" id="c2" data-comment-ids="c1"><mark class="suggestion-hl" id="s2" data-suggestion-id="s1">link</mark></mark></a></p>`;
    makeHighlightFocusable([byId('c1'), byId('c2')]);
    makeHighlightFocusable([byId('s1'), byId('s2')]);
    mergeStackedStops(root);
    expect(byId('s1').tabIndex).toBe(0);
    expect(byId('c1').tabIndex).toBe(-1);
    expect(root.querySelectorAll('[tabindex="0"]')).toHaveLength(1);
  });

  it('keeps a split comment\'s stop when it covers more than the suggestion', () => {
    root.innerHTML = `<p><mark class="comment-hl" id="c1" data-comment-ids="c1"><mark class="suggestion-hl" id="s1" data-suggestion-id="s1">see </mark></mark><a href="#x"><mark class="comment-hl" id="c2" data-comment-ids="c1">link</mark></a></p>`;
    makeHighlightFocusable([byId('c1'), byId('c2')]);
    makeHighlightFocusable([byId('s1')]);
    mergeStackedStops(root);
    expect(byId('c1').tabIndex).toBe(0);
    expect(byId('s1').tabIndex).toBe(0);
  });

  it('gives the stop back once unmerged', () => {
    const { c } = stacked();
    mergeStackedStops(root);
    unmergeStackedStops(root);
    expect(c.tabIndex).toBe(0);
    expect(c.getAttribute('role')).toBe('button');
    expect(c.getAttribute('aria-haspopup')).toBe('dialog');
    expect(c.hasAttribute('data-stacked')).toBe(false);
  });
});

describe('stackedStop', () => {
  it('resolves a merged highlight to the stop that kept the tab stop', () => {
    root.innerHTML = `<p><mark class="comment-hl" id="c" data-comment-ids="c1"><mark class="suggestion-hl" id="s" data-suggestion-id="s1">same</mark></mark></p>`;
    makeHighlightFocusable([byId('c')]);
    makeHighlightFocusable([byId('s')]);
    expect(stackedStop(byId('c'))).toBe(byId('c'));
    mergeStackedStops(root);
    expect(stackedStop(byId('c'))).toBe(byId('s'));
    expect(stackedStop(byId('s'))).toBe(byId('s'));
  });
});

describe('mergeStackedStops focus and representative', () => {
  it('returns the stop it merged into, not a partial highlight nested between', () => {
    // A full suggestion and a comment over the same text, split around a link,
    // with a partial suggestion between them in the first fragment.
    root.innerHTML = `<p><mark class="suggestion-hl" id="f1" data-suggestion-id="f"><mark class="suggestion-hl" id="p" data-suggestion-id="p"><mark class="comment-hl" id="c1" data-comment-ids="c1">ab</mark></mark></mark><a href="#x"><mark class="suggestion-hl" id="f2" data-suggestion-id="f"><mark class="comment-hl" id="c2" data-comment-ids="c1">cd</mark></mark></a></p>`;
    makeHighlightFocusable([byId('f1'), byId('f2')]);
    makeHighlightFocusable([byId('p')]);
    makeHighlightFocusable([byId('c1'), byId('c2')]);
    mergeStackedStops(root);
    expect(byId('f1').tabIndex).toBe(-1);
    expect(byId('p').tabIndex).toBe(0);
    expect(stackedStop(byId('f1'))).toBe(byId('c1'));
    unmergeStackedStops(root);
    expect(stackedStop(byId('f1'))).toBe(byId('f1'));
  });

  it('moves focus off a mark that loses its stop', () => {
    root.innerHTML = `<p><mark class="comment-hl" id="c" data-comment-ids="c1"><mark class="suggestion-hl" id="s" data-suggestion-id="s1">same</mark></mark></p>`;
    makeHighlightFocusable([byId('c')]);
    makeHighlightFocusable([byId('s')]);
    byId('c').focus();
    mergeStackedStops(root);
    expect(document.activeElement).toBe(byId('s'));
  });
});

describe('mergeStackedStops compares positions, not text', () => {
  it('keeps both stops when the joined text matches but the passages differ', () => {
    root.innerHTML = `<p><mark class="comment-hl" id="o1" data-comment-ids="o"><mark class="suggestion-hl" id="i1" data-suggestion-id="i">a</mark></mark><a href="#x"><mark class="comment-hl" id="o2" data-comment-ids="o">b</mark></a> <a href="#y"><mark class="suggestion-hl" id="i2" data-suggestion-id="i">b</mark></a></p>`;
    makeHighlightFocusable([byId('o1'), byId('o2')]);
    makeHighlightFocusable([byId('i1'), byId('i2')]);
    mergeStackedStops(root);
    expect(byId('o1').tabIndex).toBe(0);
    expect(byId('i1').tabIndex).toBe(0);
  });

  it('merges one range even when one highlight is split into more marks', () => {
    root.innerHTML = `<p><mark class="comment-hl" id="o" data-comment-ids="o"><mark class="suggestion-hl" id="i1" data-suggestion-id="i">ab</mark><code><mark class="suggestion-hl" id="i2" data-suggestion-id="i">cd</mark></code></mark></p>`;
    makeHighlightFocusable([byId('o')]);
    makeHighlightFocusable([byId('i1'), byId('i2')]);
    mergeStackedStops(root);
    expect(byId('o').tabIndex).toBe(-1);
    expect(byId('i1').tabIndex).toBe(0);
    expect(root.querySelectorAll('[tabindex="0"]')).toHaveLength(1);
  });
});
