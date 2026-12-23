// @ts-expect-error The UI has no Node type definitions.
import { cpuUsage } from 'node:process';
import { describe, expect, it } from 'vitest';
import { lineDiff } from './diff';
import { unified } from 'unified';
import remarkParse from 'remark-parse';
import remarkGfm from 'remark-gfm';
import { MAX_NESTING, nestingEstimate, nestingTooDeep, pairWork, renderPassageDiff, renderProseDiff } from './proseDiff';

function render(a: string, b: string) {
  const result = renderProseDiff(a, b)!;
  const el = document.createElement('div');
  el.innerHTML = result.html;
  return { ...result, el };
}

/**
 * CPU time this process has used, in ms. Unlike the time on the clock, it hardly
 * grows with the machine's load, so a limit on it checks the work done.
 */
const cpuTime = () => {
  const { user, system } = cpuUsage();
  return (user + system) / 1000;
};

const texts = (el: Element, sel: string) => Array.from(el.querySelectorAll(sel)).map(n => n.textContent);

describe('renderProseDiff', () => {
  it('renders unchanged documents with no markers', () => {
    const { el, changes } = render('# Title\n\nSome text.\n', '# Title\n\nSome text.\n');
    expect(changes).toBe(0);
    expect(el.querySelectorAll('ins, del')).toHaveLength(0);
    expect(el.querySelector('h1')?.textContent).toContain('Title');
  });

  it('marks a replaced word inline in a paragraph', () => {
    const { el, changes } = render('The quick brown fox.\n', 'The quick red fox.\n');
    expect(changes).toBe(1);
    expect(texts(el, 'p del.diff-del')).toEqual(['brown']);
    expect(texts(el, 'p ins.diff-ins')).toEqual(['red']);
    expect(el.querySelector('p')?.textContent).toBe('The quick brownred fox.');
  });

  it('ignores Markdown syntax and keeps formatting of the new text', () => {
    const { el } = render('Lives in `.verso` dir.\n', 'Lives in `.verso.<stem>/` dir.\n');
    expect(texts(el, 'code ins.diff-ins')).toEqual(['.<stem>/']);
    expect(el.textContent).not.toContain('`');
  });

  it('marks changes in several paragraphs, leaving unchanged ones alone', () => {
    const a = 'One stays.\n\nTwo has teh typo.\n\nThree stays.\n\nFour ends here.\n';
    const b = 'One stays.\n\nTwo has the typo.\n\nThree stays.\n\nFour ends here now.\n';
    const { el, changes } = render(a, b);
    expect(changes).toBe(2);
    const paras = el.querySelectorAll('p');
    expect(paras).toHaveLength(4);
    expect(paras[0].querySelector('ins, del')).toBeNull();
    expect(paras[2].querySelector('ins, del')).toBeNull();
    expect(texts(paras[1], 'del')).toEqual(['teh']);
    expect(texts(paras[3], 'ins')).toEqual(['now']);
  });

  it('wraps wholly added and removed blocks', () => {
    const a = 'Keep.\n\nRemove this paragraph entirely.\n';
    const b = 'Keep.\n\n## A brand new heading\n';
    const { el } = render(a, b);
    expect(texts(el, 'del.diff-block > p')).toEqual(['Remove this paragraph entirely.']);
    expect(el.querySelector('ins.diff-block > h2')?.textContent).toContain('A brand new heading');
  });

  it('places removed blocks in document order around added ones', () => {
    const a = 'Intro.\n\nOld middle text here.\n\nOutro.\n';
    const b = 'Intro.\n\nTotally different content.\n\nOutro.\n';
    const { el } = render(a, b);
    const kids = Array.from(el.children).map(c => `${c.tagName}${c.className ? '.' + c.className : ''}`);
    expect(kids).toEqual(['P', 'DEL.diff-block', 'INS.diff-block', 'P']);
  });

  it('diffs inside list items without breaking list structure', () => {
    const { el } = render('- one\n- two\n', '- one\n- three\n- four\n');
    const ul = el.querySelector('ul')!;
    expect(Array.from(ul.children).every(c => c.tagName === 'LI')).toBe(true);
    expect(texts(ul, 'del')).toEqual(['two']);
    expect(texts(ul, 'ins')).toEqual(['three', 'four']);
  });

  it('handles Unicode text', () => {
    const { el } = render('我喜欢猫。\n\nun café noir 👍\n', '我喜欢狗。\n\nun café crème 👍🏽\n');
    // The space between two changed words folds into one replacement.
    expect(texts(el, 'del')).toEqual(['猫', 'noir 👍']);
    expect(texts(el, 'ins')).toEqual(['狗', 'crème 👍🏽']);
  });

  it('strips heading ids from removed blocks', () => {
    const { el } = render('## Gone heading\n\nKeep.\n', 'Keep.\n');
    expect(el.querySelector('del.diff-block h2')?.hasAttribute('id')).toBe(false);
  });

  it('reports frontmatter changes, which the prose view does not render', () => {
    expect(render('---\ntitle: A\n---\nBody.\n', '---\ntitle: B\n---\nBody.\n').frontmatterChanged).toBe(true);
    expect(render('---\ntitle: A\n---\nBody.\n', '---\ntitle: A\n---\nBody!\n').frontmatterChanged).toBe(false);
    // Same value, different format (YAML to TOML).
    expect(render('---\ntitle = 1\n---\nBody.\n', '+++\ntitle = 1\n+++\nBody.\n').frontmatterChanged).toBe(true);
  });

  it('sanitizes raw HTML in either revision', () => {
    const { el } = render('Hi.\n', 'Hi.\n\n<script>alert(1)</script><img src=x onerror="alert(1)">\n');
    expect(el.querySelector('script')).toBeNull();
    expect(el.querySelector('[onerror]')).toBeNull();
  });

  it('treats deleted text as text, not markup', () => {
    const { el } = render('Use <b>bold</b> &lt;tag&gt; here.\n', 'Use here.\n');
    expect(el.querySelector('del b')).toBeNull();
    expect(texts(el, 'del').join('')).toContain('<tag>');
  });
});

describe('renderProseDiff: lists and tables', () => {
  const items = (el: Element) => Array.from(el.querySelectorAll('ul > *')).map(c => `${c.tagName}:${c.textContent?.trim()}`);

  it('shows a removed last, middle, or first list item as its own struck item', () => {
    const before = '- alpha\n- beta\n- gamma\n';
    expect(items(render(before, '- alpha\n- beta\n').el)).toEqual(['LI:alpha', 'LI:beta', 'LI:gamma']);
    expect(items(render(before, '- alpha\n- gamma\n').el)).toEqual(['LI:alpha', 'LI:beta', 'LI:gamma']);
    expect(items(render(before, '- beta\n- gamma\n').el)).toEqual(['LI:alpha', 'LI:beta', 'LI:gamma']);
    const { el } = render(before, '- alpha\n- gamma\n');
    expect(el.querySelector('ul > li:nth-child(2) > del.diff-del')?.textContent).toBe('beta');
    expect(el.querySelector('ul > del')).toBeNull();
  });

  it('keeps a deleted leading word inside its list item', () => {
    const { el } = render('- alpha one\n- beta\n', '- one\n- beta\n');
    expect(el.querySelector('li:first-child del')?.textContent).toBe('alpha');
    expect(el.querySelectorAll('li')).toHaveLength(2);
  });

  const table = (rows: string[]) => `| a | b |\n|---|---|\n${rows.map(r => `| ${r.split('').join(' | ')} |`).join('\n')}\n`;
  const rowTexts = (el: Element) => Array.from(el.querySelectorAll('tbody tr')).map(tr =>
    Array.from(tr.children).map(td => (td.querySelector('del') ? '-' : td.querySelector('ins') ? '+' : '') + td.textContent).join(' '));

  it('marks a changed cell, not the whole table', () => {
    const { el, changes } = render(table(['12', '34']), table(['15', '34']));
    expect(changes).toBe(1);
    expect(el.querySelectorAll('table')).toHaveLength(1);
    expect(el.querySelector('del.diff-block')).toBeNull();
    expect(texts(el, 'td del')).toEqual(['2']);
    expect(texts(el, 'td ins')).toEqual(['5']);
  });

  it('shows removed and added rows in place', () => {
    expect(rowTexts(render(table(['12', '34']), table(['12'])).el)).toEqual(['1 2', '-3 -4']);
    expect(rowTexts(render(table(['12', '34']), table(['34'])).el)).toEqual(['-1 -2', '3 4']);
    expect(rowTexts(render(table(['12']), table(['12', '56'])).el)).toEqual(['1 2', '+5 +6']);
  });

  it('does not fuse words across line breaks', () => {
    const { el } = render('line one<br>line two\n', 'line one<br>line 2\n');
    expect(texts(el, 'del')).toEqual(['two']);
    expect(texts(el, 'ins')).toEqual(['2']);
  });
});

describe('renderProseDiff: formatting and hidden content', () => {
  it('flags formatting-only edits', () => {
    const { el, changes } = render('hello **world** again\n', 'hello world again\n');
    expect(changes).toBe(1);
    expect(el.querySelector('ins.diff-format')?.getAttribute('title')).toBe('Formatting changed');
    expect(render('A [link](a.com).\n', 'A [link](b.com).\n').el.querySelector('ins.diff-format a')).not.toBeNull();
  });

  it('ignores script and style text', () => {
    const { el, changes } = render('Hi there.\n\n<script>alert(1)</script>\n', 'Hi there!\n');
    expect(changes).toBe(1);
    expect(el.textContent).not.toContain('alert');
    expect(el.querySelector('del.diff-block')).toBeNull();
  });
});

describe('renderProseDiff: review follow-ups', () => {
  it('keeps an emptied table cell in place', () => {
    const { el } = render('| a | b |\n|---|---|\n| 1 | x |\n', '| a | b |\n|---|---|\n| 1 |  |\n');
    const cells = el.querySelectorAll('tbody tr td');
    expect(cells).toHaveLength(2);
    expect(cells[1].querySelector('del')?.textContent).toBe('x');
  });

  it('keeps an emptied first cell in its own cell', () => {
    const { el } = render('| a | b |\n|---|---|\n| x | 1 |\n', '| a | b |\n|---|---|\n|  | 1 |\n');
    const cells = el.querySelectorAll('tbody tr td');
    expect(cells).toHaveLength(2);
    expect(cells[0].querySelector('del')?.textContent).toBe('x');
    expect(cells[1].querySelector('del')).toBeNull();
  });

  it('puts removed rows in the body when only the header is left', () => {
    const { el } = render('| a | b |\n|---|---|\n| 1 | 2 |\n', '| a | b |\n|---|---|\n');
    expect(el.querySelectorAll('thead tr')).toHaveLength(1);
    expect(el.querySelector('tbody tr td del')?.textContent).toBe('1');
  });

  const items = (el: Element) => Array.from(el.querySelectorAll('ul > li')).map(li =>
    (li.querySelector(':scope > del, :scope > p > del, :scope > del > p') && li.querySelector('del')?.textContent?.trim() === li.textContent?.trim() ? '-' : '') + li.textContent?.trim());

  it('shows removed items of loose and raw-HTML lists as their own items', () => {
    expect(items(render('- alpha\n\n- beta\n\n- gamma\n', '- alpha\n\n- beta\n').el)).toEqual(['alpha', 'beta', '-gamma']);
    expect(items(render('- alpha\n\n- beta\n\n- gamma\n', '- alpha\n\n- gamma\n').el)).toEqual(['alpha', '-beta', 'gamma']);
    expect(items(render('<ul><li>alpha</li><li>beta</li></ul>\n', '<ul><li>alpha</li></ul>\n').el)).toEqual(['alpha', '-beta']);
  });

  it('ignores line rewrapping', () => {
    const { el, changes } = render('hello\nworld foo\n', 'hello world\nfoo\n');
    expect(changes).toBe(0);
    expect(el.querySelectorAll('ins, del')).toHaveLength(0);
  });
});

describe('renderProseDiff: nested lists, header cells, task lists', () => {
  it('shows a removed trailing nested item as its own item', () => {
    const { el } = render('- a\n  - b\n  - c\n- d\n', '- a\n  - b\n- d\n');
    const nested = el.querySelector('ul ul')!;
    const items = Array.from(nested.children).map(li => [li.tagName, li.textContent?.trim(), !!li.querySelector('del')]);
    expect(items).toEqual([['LI', 'b', false], ['LI', 'c', true]]);
    expect(el.querySelectorAll(':scope > ul > li')).toHaveLength(2);
  });

  it('marks words and removals in nested lists without touching the parent text', () => {
    const { el } = render('- a\n  - one two\n  - gone\n', '- a\n  - one three\n');
    expect(texts(el, 'ul ul del')).toEqual(['two', 'gone']);
    expect(texts(el, 'ul ul ins')).toEqual(['three']);
    expect(el.querySelector(':scope > ul > li')?.firstChild?.textContent?.trim()).toBe('a');
  });

  it('keeps a removed header cell a header cell', () => {
    const { el } = render('| a | b | c |\n|---|---|---|\n| 1 | 2 | 3 |\n', '| a | c |\n|---|---|\n| 1 | 3 |\n');
    const head = el.querySelector('thead tr')!;
    expect(Array.from(head.children).map(c => c.tagName)).toEqual(['TH', 'TH', 'TH']);
    expect(head.children[1].querySelector('del')?.textContent).toBe('b');
  });

  it('flags only the toggled task item as formatting', () => {
    const { el, changes } = render('- [ ] one\n- [ ] two\n', '- [x] one\n- [ ] two\n');
    expect(changes).toBe(1);
    expect(el.querySelector('ul.diff-format, ins.diff-block')).toBeNull();
    const flagged = el.querySelectorAll('li ins.diff-format');
    expect(flagged).toHaveLength(1);
    expect(flagged[0].textContent?.trim()).toBe('one');
  });

  it('omits heading permalinks', () => {
    const { el } = render('# Title\n\nText.\n', '# Title\n\nText!\n');
    expect(el.querySelector('.heading-anchor')).toBeNull();
  });
});

describe('renderProseDiff: reference links, trailing columns, code spacing', () => {
  it('flags a changed reference-link target', () => {
    const { el, changes } = render('Read [site][ref].\n\n[ref]: /old\n', 'Read [site][ref].\n\n[ref]: /new\n');
    expect(changes).toBe(1);
    expect(el.querySelector('ins.diff-format a')?.getAttribute('href')).toBe('/new');
  });

  it('keeps a removed last column as separate cells', () => {
    const { el } = render('| alpha | beta | gamma |\n|---|---|---|\n| 1 | 2 | 3 |\n', '| alpha | beta |\n|---|---|\n| 1 | 2 |\n');
    const head = Array.from(el.querySelector('thead tr')!.children).map(c => [c.tagName, c.textContent, !!c.querySelector('del')]);
    expect(head).toEqual([['TH', 'alpha', false], ['TH', 'beta', false], ['TH', 'gamma', true]]);
    const body = Array.from(el.querySelector('tbody tr')!.children).map(c => [c.tagName, c.textContent, !!c.querySelector('del')]);
    expect(body).toEqual([['TD', '1', false], ['TD', '2', false], ['TD', '3', true]]);
  });

  it('flags whitespace-only edits in code blocks', () => {
    const { el, changes } = render('```\nprint("a b")\n```\n', '```\nprint("a  b")\n```\n');
    expect(changes).toBe(1);
    expect(el.querySelector('ins.diff-format pre')).not.toBeNull();
  });

  it('renders many unmatched added blocks', () => {
    const md = Array.from({ length: 3000 }, (_, i) => `Paragraph number ${i}.`).join('\n\n');
    const t = cpuTime();
    const { changes } = renderProseDiff('', md)!;
    expect(changes).toBe(3000);
    expect(cpuTime() - t).toBeLessThan(5000);
  });
});

describe('renderProseDiff: cell alignment and code spans', () => {
  const rows = (el: Element) => Array.from(el.querySelectorAll('tr')).map(tr =>
    Array.from(tr.children).map(c => `${c.tagName}:${c.querySelector('del') && !c.querySelector('ins') && c.textContent === c.querySelector('del')!.textContent ? '-' : ''}${c.textContent}`));

  it('does not match words across columns', () => {
    const { el } = render('| alpha | beta |\n|---|---|\n| 1 | 2 |\n', '| beta | alpha |\n|---|---|\n| 1 | 2 |\n');
    const head = el.querySelector('thead tr')!;
    expect(head.children).toHaveLength(2);
    expect(Array.from(head.children).map(c => [c.querySelector('del')?.textContent, c.querySelector('ins')?.textContent]))
      .toEqual([['alpha', 'beta'], ['beta', 'alpha']]);
  });

  it('keeps consecutive removed columns in their own cells, in order', () => {
    const { el } = render('| a | b | c | d |\n|---|---|---|---|\n| 1 | 2 | 3 | 4 |\n', '| a | d |\n|---|---|\n| 1 | 4 |\n');
    expect(rows(el)).toEqual([
      ['TH:a', 'TH:-b', 'TH:-c', 'TH:d'],
      ['TD:1', 'TD:-2', 'TD:-3', 'TD:4'],
    ]);
  });

  it('does not add a cell when a surviving cell is emptied during a column removal', () => {
    const { el } = render('| a | b | c |\n|---|---|---|\n| 1 | 2 | 3 |\n', '| a | c |\n|---|---|\n| 1 |  |\n');
    const body = el.querySelector('tbody tr')!;
    expect(body.children).toHaveLength(3);
    expect(Array.from(body.children).map(c => c.textContent)).toEqual(['1', '2', '3']);
    expect(body.children[2].querySelector('del')?.textContent).toBe('3');
  });

  it('flags whitespace-only edits inside inline code', () => {
    const para = render('Run `a b` now.\n', 'Run `a  b` now.\n');
    expect(para.changes).toBe(1);
    expect(para.el.querySelector('ins.diff-format code')).not.toBeNull();
    const item = render('- Run `a b` now\n- other\n', '- Run `a  b` now\n- other\n');
    expect(item.changes).toBe(1);
    expect(item.el.querySelectorAll('li ins.diff-format')).toHaveLength(1);
  });

  it('still ignores prose rewrapping around unchanged inline code', () => {
    const { changes } = render('Run `a b`\nnow please.\n', 'Run `a b` now\nplease.\n');
    expect(changes).toBe(0);
  });
});

describe('renderProseDiff: block pairing', () => {
  const kinds = (el: Element) => Array.from(el.children).map(c =>
    c.matches('del.diff-block') ? `-${c.textContent?.trim()}` : c.matches('ins.diff-block') ? `+${c.textContent?.trim()}` : `=${c.textContent?.trim()}`);

  const D = 'This is the old intro, and it is about cats and their habits.';
  const S = 'The store keeps every revision on disk.';
  const N = 'This is a new note, and it is about the weather at sea.';

  it('pairs an edited paragraph past an unrelated one that shares stop words', () => {
    const { el } = render(`${D}\n\n${S}\n`, 'The store keeps each revision on disk.\n\n' + N + '\n');
    expect(kinds(el)).toEqual([`-${D}`, '=The store keeps everyeach revision on disk.', `+${N}`]);
    expect(texts(el, 'p del.diff-del')).toEqual(['every']);
    expect(texts(el, 'p ins.diff-ins')).toEqual(['each']);
  });

  it('pairs an emphasis-only edit past an unrelated paragraph', () => {
    const { el } = render(`${D}\n\n${S}\n`, 'The store keeps *every* revision on disk.\n\n' + N + '\n');
    const blocks = Array.from(el.children).map(c => c.className);
    expect(blocks).toEqual(['diff-block', 'diff-block diff-format', 'diff-block']);
    expect(el.children[0].tagName).toBe('DEL');
    expect(el.querySelector('ins.diff-format em')?.textContent).toBe('every');
    expect(el.children[2].textContent?.trim()).toBe(N);
  });

  it('does not pair unrelated paragraphs that share more words than the real edit', () => {
    // d and n share 11 words, nearly all of them function words; S and S' share 6.
    const d = 'This is the part of the plan that is about the budget for the year.';
    const n = 'This is the part of the note that is about the trip to the coast.';
    const { el } = render(`${d}\n\n${S}\n`, `The store keeps each revision on disk.\n\n${n}\n`);
    expect(kinds(el)).toEqual([`-${d}`, '=The store keeps everyeach revision on disk.', `+${n}`]);
  });

  it('marks both paragraphs inline when two edited paragraphs swap places', () => {
    const p = 'Alpha paragraph talks about apples, pears, and plums.';
    const q = 'Beta paragraph discusses rivers, lakes, and oceans.';
    const { el } = render(`${p}\n\n${q}\n`, 'Beta paragraph discusses rivers, ponds, and oceans.\n\nAlpha paragraph talks about apples, figs, and plums.\n');
    expect(el.querySelectorAll('ins.diff-block, del.diff-block')).toHaveLength(0);
    expect(texts(el, 'del.diff-del')).toEqual(['lakes', 'pears']);
    expect(texts(el, 'ins.diff-ins')).toEqual(['ponds', 'figs']);
  });
});

describe('renderProseDiff: empty blocks', () => {
  it('skips blocks left empty by the sanitizer', () => {
    const { el, changes } = render('Hi.\n', 'Hi.\n\n<p><svg width="10" height="10"><circle r="4"></circle></svg></p>\n');
    expect(changes).toBe(0);
    expect(el.querySelector('ins.diff-block')).toBeNull();
  });

  it('still shows an added image-only block', () => {
    const { changes, el } = render('Hi.\n', 'Hi.\n\n![logo](logo.png)\n');
    expect(changes).toBe(1);
    expect(el.querySelector('ins.diff-block img')).not.toBeNull();
  });
});

describe('renderProseDiff: spacing after deletions', () => {
  it('tags an insertion inside a link that follows a deletion', () => {
    const { el } = render('Read the [getting started](a.md) page.\n', 'Read the [quick start guide](a.md) page.\n');
    const ins = el.querySelector('a ins.diff-ins');
    expect(ins?.classList.contains('diff-after-del')).toBe(true);
  });

  it('tags plain sibling replacements too, but not standalone insertions', () => {
    const { el } = render('A brown fox.\n', 'A red quick fox.\n');
    expect(el.querySelector('ins.diff-ins')?.classList.contains('diff-after-del')).toBe(true);
    const add = render('A fox.\n', 'A quick fox.\n').el.querySelector('ins.diff-ins');
    expect(add?.classList.contains('diff-after-del')).toBe(false);
  });
});

describe('renderProseDiff: images in cells, blockquotes, pairing cost', () => {
  it('keeps a removed image in an emptied cell, struck through', () => {
    const { el, changes } = render('| a | b |\n|---|---|\n| 1 | ![logo](old.png) |\n', '| a | b |\n|---|---|\n| 1 |  |\n');
    expect(changes).toBe(1);
    const cell = el.querySelectorAll('tbody td')[1];
    expect(cell.querySelector('del.diff-del img')?.getAttribute('src')).toBe('old.png');
  });

  it('diffs a table inside a blockquote by cell', () => {
    const { el } = render('> | alpha | beta | gamma |\n> |---|---|---|\n> | 1 | 2 | 3 |\n', '> | alpha | beta |\n> |---|---|\n> | 1 | 2 |\n');
    const head = Array.from(el.querySelectorAll('blockquote thead th')).map(c => [c.textContent, !!c.querySelector('del')]);
    expect(head).toEqual([['alpha', false], ['beta', false], ['gamma', true]]);
    expect(el.querySelector('del.diff-block, ins.diff-block')).toBeNull();
  });

  it('diffs a list and paragraphs inside a blockquote', () => {
    const { el } = render('> Intro line.\n>\n> - one\n> - two\n> - three\n', '> Intro line here.\n>\n> - one\n> - three\n');
    expect(texts(el, 'blockquote p ins.diff-ins')).toEqual(['here']);
    const items = Array.from(el.querySelectorAll('blockquote li')).map(li => [li.textContent?.trim(), !!li.querySelector('del')]);
    expect(items).toEqual([['one', false], ['two', true], ['three', false]]);
  });

  it('pairs many removed paragraphs against one long replacement quickly', () => {
    const old = Array.from({ length: 2000 }, (_, i) => `Removed paragraph ${i} about topic${i}.`).join('\n\n');
    const long = Array.from({ length: 20000 }, (_, i) => `word${i}`).join(' ');
    const t = cpuTime();
    const { changes } = renderProseDiff(old, long)!;
    expect(changes).toBe(2001);
    expect(cpuTime() - t).toBeLessThan(5000);
  });
});

describe('renderProseDiff: table-wide columns, tables in list items, author classes', () => {
  const cells = (tr: Element) => Array.from(tr.children).map(c =>
    (c.querySelector('del') && !c.querySelector('ins') ? '-' : c.querySelector('ins') && !c.querySelector('del') ? '+' : '')
    + (c.querySelector('del') && c.querySelector('ins') ? `${c.querySelector('del')!.textContent}>${c.querySelector('ins')!.textContent}` : c.textContent));

  it('applies the header column mapping to every row', () => {
    const { el } = render('| A | B | C |\n|---|---|---|\n| 1 | 2 | 3 |\n', '| A | C |\n|---|---|\n| 1 | 2 |\n');
    expect(cells(el.querySelector('thead tr')!)).toEqual(['A', '-B', 'C']);
    // B's value is removed under B, and C's 3→2 edit shows under C.
    expect(cells(el.querySelector('tbody tr')!)).toEqual(['1', '-2', '3>2']);
  });

  it('diffs a table inside a list item by cell', () => {
    const before = '<ul><li>Intro<table><tr><th>alpha</th><th>beta</th><th>gamma</th></tr></table></li></ul>\n';
    const after = '<ul><li>Intro<table><tr><th>alpha</th><th>beta</th></tr></table></li></ul>\n';
    const { el } = render(before, after);
    const row = el.querySelector('li table tr')!;
    expect(Array.from(row.children).map(c => [c.tagName, c.textContent, !!c.querySelector('del')]))
      .toEqual([['TH', 'alpha', false], ['TH', 'beta', false], ['TH', 'gamma', true]]);
  });

  it('places many unmatched removals without quadratic cost', () => {
    const old = Array.from({ length: 5000 }, (_, i) => `Old paragraph ${i} xq${i}.`).join('\n\n');
    const t = cpuTime();
    const { changes } = renderProseDiff(old, '')!;
    expect(changes).toBe(5000);
    expect(cpuTime() - t).toBeLessThan(5000);
  });

  it('ignores diff marker classes written by the author', () => {
    const md = 'Text.\n\n<del class="diff-block">Looks removed</del>\n';
    const { el, changes } = render(md, md);
    expect(changes).toBe(0);
    expect(el.querySelector('.diff-block')).toBeNull();
    expect(el.textContent).toContain('Looks removed');
  });
});

describe('renderProseDiff: inline images and ambiguous column changes', () => {
  it('shows an image removed from a paragraph struck through, in place', () => {
    const { el, changes } = render('See ![logo](a.png) now and later.\n', 'See now and later.\n');
    expect(changes).toBe(1);
    expect(el.querySelector('p del.diff-del img')?.getAttribute('src')).toBe('a.png');
    expect(el.querySelector('.diff-format')).toBeNull();
  });

  it('marks an image added to a paragraph', () => {
    const { el } = render('See now and later.\n', 'See ![logo](a.png) now and later.\n');
    expect(el.querySelector('p ins.diff-ins img')?.getAttribute('src')).toBe('a.png');
  });

  it('shows a replaced image as removed then added', () => {
    const { el } = render('Logo: ![a](old.png) here.\n', 'Logo: ![b](new.png) here.\n');
    expect(el.querySelector('del.diff-del img')?.getAttribute('src')).toBe('old.png');
    expect(el.querySelector('ins.diff-ins img')?.getAttribute('src')).toBe('new.png');
  });

  it('keeps unchanged images when words around them change', () => {
    const { el } = render('One ![i](a.png) two three.\n', 'One ![i](a.png) two four.\n');
    expect(el.querySelectorAll('img')).toHaveLength(1);
    expect(el.querySelector('del img, ins img')).toBeNull();
    expect(texts(el, 'del')).toEqual(['three']);
  });

  it('pairs a renamed header with the column whose body cells match', () => {
    const { el } = render('| A | B | C |\n|---|---|---|\n| 1 | 2 | 3 |\n| 4 | 5 | 6 |\n', '| A | X |\n|---|---|\n| 1 | 3 |\n| 4 | 6 |\n');
    const head = Array.from(el.querySelectorAll('thead th')).map(c => [c.querySelector('del')?.textContent ?? null, c.querySelector('ins')?.textContent ?? null, c.textContent]);
    expect(head).toEqual([[null, null, 'A'], ['B', null, 'B'], ['C', 'X', 'C X']]);
    const body = Array.from(el.querySelectorAll('tbody tr:first-child td')).map(c => [!!c.querySelector('del'), !!c.querySelector('ins'), c.textContent]);
    expect(body).toEqual([[false, false, '1'], [true, false, '2'], [false, false, '3']]);
  });
});

describe('renderProseDiff: document characters in the marker ranges', () => {
  const GH = ''; // Font Awesome GitHub glyph (private use)
  const OBJ = '￼';

  it('keeps a private-use glyph that appears on both sides', () => {
    const { el } = render(`Click ${GH} to open.\n`, `Click ${GH} to view.\n`);
    expect(el.querySelector('p')!.textContent).toBe(`Click ${GH} to openview.`);
    expect(texts(el, 'del')).toEqual(['open']);
    expect(el.querySelectorAll('img')).toHaveLength(0);
  });

  it('marks a glyph that is removed or added, as text', () => {
    const removed = render(`Star ${GH} us today.\n`, 'Star us today.\n').el;
    expect(texts(removed, 'del')).toEqual([GH]);
    const added = render('Star us today.\n', `Star ${GH} us today.\n`).el;
    expect(texts(added, 'ins')).toEqual([GH]);
  });

  it('marks a removed or added glyph as text when the block has images', () => {
    const removed = render(`Star ${GH} ![i](a.png) us.\n`, 'Star ![i](a.png) us.\n').el;
    expect(texts(removed, 'del')).toEqual([GH]);
    expect(removed.querySelectorAll('del img, ins img')).toHaveLength(0);
    const added = render('Star ![i](a.png) us.\n', `Star ${GH} ![i](a.png) us.\n`).el;
    expect(texts(added, 'ins')).toEqual([GH]);
    expect(added.querySelectorAll('del img, ins img')).toHaveLength(0);
  });

  it('keeps glyphs and images apart in a block with images', () => {
    const { el } = render(`A ${GH} ![x](a.png) b ![y](b.png) end.\n`, `A ${GH} b ![y](b.png) finish.\n`);
    expect(el.querySelector('p')!.textContent).toContain(GH);
    expect(Array.from(el.querySelectorAll('del img')).map(i => i.getAttribute('src'))).toEqual(['a.png']);
    expect(el.querySelectorAll('p > img')).toHaveLength(1);
    expect(texts(el, 'del').join('')).toContain('end');
  });

  it('treats a literal U+FFFC as text, not as an image', () => {
    const both = render(`Odd ${OBJ} char ![i](a.png) here.\n`, `Odd ${OBJ} char ![i](a.png) there.\n`).el;
    expect(both.querySelector('p')!.textContent).toContain(OBJ);
    expect(both.querySelectorAll('del img, ins img')).toHaveLength(0);
    expect(texts(both, 'del')).toEqual(['here']);
    const oldOnly = render(`Odd ${OBJ} char ![i](a.png) here.\n`, 'Odd char ![i](a.png) here.\n').el;
    expect(texts(oldOnly, 'del')).toEqual([OBJ]);
    expect(oldOnly.querySelectorAll('del img, ins img')).toHaveLength(0);
    const newOnly = render('Odd char here.\n', `Odd ${OBJ} char here.\n`).el;
    expect(texts(newOnly, 'ins')).toEqual([OBJ]);
  });

  it('keeps a literal U+001F (the cell separator) as text', () => {
    const { el } = render('a\u001fb c.\n', 'a\u001fb d.\n');
    expect(el.querySelector('p')!.textContent).toContain('a\u001fb');
  });
});

describe('renderProseDiff: deletions next to images, column map on whole rows', () => {
  const cellParts = (td: Element) => Array.from(td.childNodes).map(n =>
    n.nodeType === 3 ? (n.textContent?.trim() ? `t:${n.textContent.trim()}` : null)
    : (n as Element).tagName === 'IMG' ? 'img'
    : (n as Element).matches('del') ? `-${n.textContent?.trim()}` : `?${(n as Element).tagName}`).filter(Boolean);

  it('shows a word removed after an image in a cell', () => {
    const { el, changes } = render('| Logo |\n|---|\n| ![logo](logo.png) old |\n', '| Logo |\n|---|\n| ![logo](logo.png) |\n');
    expect(changes).toBe(1);
    expect(cellParts(el.querySelector('tbody td')!)).toEqual(['img', '-old']);
  });

  it('shows a word removed before an image in a cell, before it', () => {
    const { el } = render('| Logo |\n|---|\n| old ![logo](logo.png) |\n', '| Logo |\n|---|\n| ![logo](logo.png) |\n');
    expect(cellParts(el.querySelector('tbody td')!)).toEqual(['-old', 'img']);
  });

  it('keeps deletions on the correct side of an image in a paragraph', () => {
    const { el } = render('Start ![i](a.png) the long ending stays.\n', '![i](a.png) the long ending stays.\n');
    const kids = Array.from(el.querySelector('p')!.childNodes).map(n => (n as Element).tagName ?? 'TEXT');
    expect(kids.indexOf('DEL')).toBeLessThan(kids.indexOf('IMG'));
    expect(texts(el, 'del')).toEqual(['Start']);
  });

  it('places added and removed rows under the right headers when a column is removed', () => {
    const { el } = render(
      '| A | B | C |\n|---|---|---|\n| 1 | 2 | 3 |\n',
      '| A | C |\n|---|---|\n| 1 | 3 |\n| 4 | 6 |\n',
    );
    const rows = Array.from(el.querySelectorAll('tr')).map(tr => Array.from(tr.children).map(c => c.textContent?.trim()));
    expect(rows[0]).toEqual(['A', 'B', 'C']);
    for (const row of rows) expect(row).toHaveLength(3);
    // The added row 4 | 6 gets an empty cell under the removed column B.
    expect(rows).toContainEqual(['4', '', '6']);
    expect(el.querySelector('tbody tr:last-child td:last-child ins')?.textContent).toBe('6');
  });

  it('gives a removed row an empty cell under an added column', () => {
    const { el } = render(
      '| A | C |\n|---|---|\n| 1 | 3 |\n| 7 | 9 |\n',
      '| A | B | C |\n|---|---|---|\n| 1 | 2 | 3 |\n',
    );
    for (const tr of Array.from(el.querySelectorAll('tr'))) expect(tr.children).toHaveLength(3);
    const rows = Array.from(el.querySelectorAll('tr')).map(tr => Array.from(tr.children).map(c => c.textContent?.trim()));
    expect(rows).toContainEqual(['7', '', '9']);
  });
});

describe('renderProseDiff: image identity, line breaks, nested block placement, column cost', () => {
  it('keeps a surviving image when the image before it is removed', () => {
    const { el } = render('Logos ![a](a.png) ![b](b.png) here.\n', 'Logos ![b](b.png) here.\n');
    expect(Array.from(el.querySelectorAll('del img')).map(i => i.getAttribute('src'))).toEqual(['a.png']);
    expect(el.querySelectorAll('ins img')).toHaveLength(0);
    expect(Array.from(el.querySelectorAll('img')).map(i => i.getAttribute('src'))).toEqual(['a.png', 'b.png']);
  });

  it('still shows a replaced image as removed then added', () => {
    const { el } = render('Logo ![a](a.png) here.\n', 'Logo ![b](b.png) here.\n');
    expect(el.querySelector('del img')?.getAttribute('src')).toBe('a.png');
    expect(el.querySelector('ins img')?.getAttribute('src')).toBe('b.png');
  });

  it('keeps a deletion after a line break on its own line', () => {
    const { el } = render('keep<br>old\n', 'keep<br>\n');
    const p = el.querySelector('p')!;
    expect(p.querySelector('tr, td')).toBeNull();
    const kids = Array.from(p.childNodes).map(n => (n as Element).tagName ?? 'TEXT');
    expect(kids.indexOf('DEL')).toBeGreaterThan(kids.indexOf('BR'));
    expect(texts(el, 'del')).toEqual(['old']);
  });

  it('keeps a deletion before a line break on the line above', () => {
    const { el } = render('keep old<br>tail line here\n', 'keep<br>tail line here\n');
    const kids = Array.from(el.querySelector('p')!.childNodes).map(n => (n as Element).tagName ?? 'TEXT');
    expect(kids.indexOf('DEL')).toBeLessThan(kids.indexOf('BR'));
  });

  it('shows a removed nested list between the paragraphs it sat between', () => {
    const before = '- Intro paragraph here.\n\n  - nested one\n  - nested two\n\n  Closing paragraph here.\n';
    const after = '- Intro paragraph here.\n\n  Closing paragraph here.\n';
    const { el } = render(before, after);
    const li = el.querySelector('ul > li')!;
    const kids = Array.from(li.children).map(c => c.tagName + ':' + (c.textContent ?? '').trim().split(/\s+/)[0]);
    expect(kids).toEqual(['P:Intro', 'UL:nested', 'P:Closing']);
    expect(li.querySelector('ul del')).not.toBeNull();
  });

  it('bounds column alignment work on very wide changed tables', () => {
    // 200 renamed headers become 199 (one removed), over 20 body rows: the pairing
    // work (200 × 199 × 40) is past COLUMN_WORK_LIMIT, so the run pairs leftmost.
    // Body cells shift by one column, so body agreement alone would pair old i+1
    // with new i; leftmost pairs old i with new i.
    const m = 200;
    const rows = 20;
    const row = (cells: string[]) => '| keep | ' + cells.join(' | ') + ' |\n';
    const sep = (n: number) => '|' + '---|'.repeat(n + 1) + '\n';
    const oldHead = Array.from({ length: m }, (_, i) => `c${i}`);
    const newHead = Array.from({ length: m - 1 }, (_, i) => `d${i}`);
    const oldBody = Array.from({ length: m }, (_, i) => `x${i}`);
    const newBody = Array.from({ length: m - 1 }, (_, i) => `x${i + 1}`);
    const a = row(oldHead) + sep(m) + row(oldBody).repeat(rows);
    const b = row(newHead) + sep(m - 1) + row(newBody).repeat(rows);
    const t = cpuTime();
    const { el } = render(a, b);
    expect(cpuTime() - t).toBeLessThan(10000);
    // The tables pair (so column alignment actually runs), not whole-block replace.
    expect(el.querySelector('del.diff-block, ins.diff-block')).toBeNull();
    const head = el.querySelectorAll('thead th');
    expect(head[1].querySelector('del')?.textContent).toBe('c0');
    expect(head[1].querySelector('ins')?.textContent).toBe('d0');
    expect(head[m].querySelector('del')?.textContent).toBe(`c${m - 1}`);
    expect(head[m].querySelector('ins')).toBeNull();
  });

  it('pairs a smaller changed header run by body agreement (no fallback)', () => {
    const { el } = render('| A | B | C |\n|---|---|---|\n| 1 | 2 | 3 |\n', '| A | X |\n|---|---|\n| 1 | 3 |\n');
    const head = el.querySelectorAll('thead th');
    expect(head[1].querySelector('ins')).toBeNull(); // B removed on its own
    expect(head[2].querySelector('ins')?.textContent).toBe('X'); // C renamed to X
  });
});

describe('renderProseDiff: break-only edits, row matching with removed columns, quoted tables in items', () => {
  it('flags adding or removing a line break as a formatting change', () => {
    for (const [a, b] of [['one two\n', 'one<br>two\n'], ['one<br>two\n', 'one two\n']]) {
      const { el, changes } = render(a, b);
      expect(changes).toBe(1);
      expect(el.querySelector('ins.diff-format')).not.toBeNull();
    }
  });

  it('matches surviving rows on shared columns when a column and a row are removed', () => {
    const { el } = render(
      '| A | B | C |\n|---|---|---|\n| 1 | 2 | 3 |\n| 4 | 5 | 6 |\n',
      '| A | C |\n|---|---|\n| 4 | 6 |\n',
    );
    const rows = Array.from(el.querySelectorAll('tbody tr')).map(tr => Array.from(tr.children).map(c =>
      (c.querySelector('del') && !c.querySelector('ins') ? '-' : c.querySelector('ins') ? '+' : '') + c.textContent?.trim()));
    // 1 | 2 | 3 is removed; 4 | 6 is the surviving row, with 5 struck under B.
    expect(rows).toEqual([['-1', '-2', '-3'], ['4', '-5', '6']]);
  });

  it('diffs a table in a blockquote inside a list item by cell', () => {
    const before = '- Item\n\n  > | alpha | beta | gamma |\n  > |---|---|---|\n  > | 1 | 2 | 3 |\n';
    const after = '- Item\n\n  > | alpha | beta |\n  > |---|---|\n  > | 1 | 2 |\n';
    const { el } = render(before, after);
    const head = Array.from(el.querySelectorAll('li blockquote thead th')).map(c => [c.textContent, !!c.querySelector('del')]);
    expect(head).toEqual([['alpha', false], ['beta', false], ['gamma', true]]);
    const body = Array.from(el.querySelectorAll('li blockquote tbody td')).map(c => c.textContent);
    expect(body).toEqual(['1', '2', '3']);
  });
});

describe('code spacing alongside word edits', () => {
  it('flags a re-indented code line even when a word in the block also changed', () => {
    const { el, changes } = render('```\nif x:\n    run(a)\n```\n', '```\nif y:\n  run(a)\n```\n');
    expect(el.querySelector('ins.diff-block.diff-format pre')).not.toBeNull();
    expect(el.querySelector('ins.diff-ins')?.textContent).toBe('y');
    expect(changes).toBe(2);
  });

  it('leaves a code block with only word edits unflagged', () => {
    const { el } = render('```\nif x:\n    run(a)\n```\n', '```\nif y:\n    run(a)\n```\n');
    expect(el.querySelector('.diff-format')).toBeNull();
  });
});

describe('renderProseDiff: pairing in large runs', () => {
  const topics = ['amber', 'birch', 'cedar', 'delta', 'ember', 'fjord', 'grove', 'harbor', 'island', 'jasper'];
  const edited = (i: number, word: string) =>
    `Section ${i} explains the ${topics[i % 10]} rule for item${i}, covering ${word} cases and edge${i} details.`;
  const run = (word: string) => Array.from({ length: 100 }, (_, i) => edited(i, word)).join('\n\n');
  const fresh = Array.from({ length: 12 }, (_, i) => `Brand new intro paragraph ${i} about novel${i} things.`).join('\n\n');
  const sections = (el: Element) => Array.from(el.querySelectorAll('p')).filter(p => p.textContent!.startsWith('Section'));

  it('marks every edit inline when blocks are inserted ahead of a long edited run', () => {
    const { el } = render(run('simple'), `${fresh}\n\n${run('tricky')}`);
    const ps = sections(el);
    expect(ps).toHaveLength(100);
    expect(ps.filter(p => p.closest('.diff-block'))).toHaveLength(0);
    expect(ps.every(p => p.querySelector('ins.diff-ins')?.textContent === 'tricky')).toBe(true);
    expect(el.querySelectorAll('ins.diff-block')).toHaveLength(12);
  });

  it('marks every edit inline when blocks are deleted ahead of a long edited run', () => {
    const { el } = render(`${fresh}\n\n${run('simple')}`, run('tricky'));
    const ps = sections(el).filter(p => !p.closest('del.diff-block'));
    expect(ps).toHaveLength(100);
    expect(ps.filter(p => p.closest('.diff-block'))).toHaveLength(0);
    expect(el.querySelectorAll('del.diff-block')).toHaveLength(12);
  });
});

describe('renderProseDiff: ids in added nested blocks', () => {
  it('keeps heading ids in a blockquote added to an edited list item', () => {
    const { el } = render('- alpha item text\n', '- alpha item text here\n\n  > ## Nested Heading\n');
    expect(el.querySelector('li ins.diff-block h2')?.id).toContain('nested-heading');
  });
});

describe('renderProseDiff: pairing cost in large runs', () => {
  it('bounds candidates when removed blocks share rare words with many added blocks', () => {
    // Each added block has a word shared with 3 others; each removed block carries all of
    // those words. n * n is well above PAIR_ALL_LIMIT.
    const n = 200;
    const adds = Array.from({ length: n }, (_, i) => `Added text g${Math.floor(i / 4)} more words here.`).join('\n\n');
    const dels = Array.from({ length: n }, (_, i) =>
      Array.from({ length: n / 4 }, (_, k) => `g${(i * 7 + k) % (n / 4)}`).join(' ')).join('\n\n');
    pairWork.scored = 0;
    renderProseDiff(dels, adds);
    // At most 17 nearby and 16 far candidates per removed block; uncapped, all n * n
    // pairs. Counted, not timed, as the time depends on the machine's load.
    expect(pairWork.scored).toBeGreaterThan(17 * n);
    expect(pairWork.scored).toBeLessThanOrEqual(33 * n);
  }, 60_000);
});

describe('renderProseDiff: ids in nested blocks of edited list items', () => {
  it('keeps ids on an added nested list and strips them from a removed one', () => {
    const added = render('- alpha item text\n', '- alpha item text here\n  <ul><li id="keep">one</li></ul>\n');
    expect(added.el.querySelector('li#user-content-keep, li#keep')).not.toBeNull();
    const removed = render('- alpha item text\n  <ul><li id="gone">one</li></ul>\n', '- alpha item text here\n');
    expect(removed.el.querySelector('[id$="gone"]')).toBeNull();
  });
});

describe('renderProseDiff: paragraph order around nested blocks, deep nesting', () => {
  const kidsOf = (li: Element) => Array.from(li.children).map(c => c.tagName + ':' + (c.textContent ?? '').trim().split(/\s+/)[0]);

  it('shows a paragraph removed before a nested list before it', () => {
    const { el } = render('- first para\n\n  second para\n\n  - x\n', '- first para\n\n  - x\n');
    expect(kidsOf(el.querySelector('ul > li')!)).toEqual(['P:first', 'DEL:second', 'UL:x']);
  });

  it('aligns removals around the nested block they sat next to, not a newly added one', () => {
    const keep = 'The opening paragraph of this item stays the same.';
    const before = `- ${keep}\n\n  - x\n\n  removed para\n`;
    const { el } = render(before, `- ${keep}\n\n  > added quote\n\n  - x\n`);
    const kids = kidsOf(el.querySelector('ul > li')!);
    expect(kids).toEqual(['P:The', 'BLOCKQUOTE:added', 'UL:x', 'DEL:removed']);
    expect(el.querySelector('li > blockquote ins.diff-block')).not.toBeNull();
    expect(el.innerHTML).not.toMatch(/[\uF000-\uF8FF\u001f]/);
  });

  it('keeps edge whitespace out of a paragraph removed before a nested list', () => {
    for (const [before, after] of [
      ['- Intro para\n\n  Removed para\n\n  - nested one\n  - nested two\n', '- Intro para\n\n  - nested one\n  - nested two\n'],
      ['- Intro para\n  Removed para\n  - nested one\n', '- Intro para\n  - nested one\n'],
    ]) {
      const { el } = render(before, after);
      expect(texts(el, 'del')).toEqual(['Removed para']);
    }
  });

  it('shows a paragraph removed after a nested list after it', () => {
    const { el } = render('- first para\n\n  - x\n\n  third para\n', '- first para\n\n  - x\n');
    expect(kidsOf(el.querySelector('ul > li')!)).toEqual(['P:first', 'UL:x', 'DEL:third']);
  });

  it('keeps a removed paragraph between the nested list and the paragraph after it', () => {
    const { el } = render('- first\n\n  - x\n\n  gone para\n\n  last\n', '- first\n\n  - x\n\n  last\n');
    const li = el.querySelector('ul > li')!;
    expect(li.textContent?.replace(/\s+/g, ' ').trim()).toBe('first x gone para last');
    expect(texts(el, 'del')).toEqual(['gone para']);
  });

  it('shows a paragraph removed before a nested table or blockquote before it', () => {
    for (const block of ['| h |\n  |---|\n  | v |', '> quoted']) {
      const { el } = render(`- first para\n\n  second para\n\n  ${block}\n`, `- first para\n\n  ${block}\n`);
      const kids = kidsOf(el.querySelector('ul > li')!);
      expect(kids.slice(0, 2)).toEqual(['P:first', 'DEL:second']);
      // A table sits in its .table-scroll wrapper.
      expect(kids[2]).toMatch(/^(DIV|BLOCKQUOTE):/);
      if (kids[2].startsWith('DIV')) expect(el.querySelector('ul > li > div.table-scroll > table')).not.toBeNull();
    }
  });

  it('keeps removed paragraphs in order around two nested blocks', () => {
    const keep = 'The opening paragraph of this item stays the same.';
    const before = `- ${keep}\n\n  gone\n\n  - x\n\n  went\n\n  > q\n\n  left\n`;
    const { el } = render(before, `- ${keep}\n\n  - x\n\n  > q\n`);
    const li = el.querySelector('ul > li')!;
    expect(kidsOf(li)).toEqual(['P:The', 'DEL:gone', 'UL:x', 'DEL:went', 'BLOCKQUOTE:q', 'DEL:left']);
  });

  const quote = (depth: number, text: string) => '>'.repeat(depth) + ' ' + text + '\n';
  const list = (depth: number, leaf: string) =>
    Array.from({ length: depth }, (_, i) => '  '.repeat(i) + `- item ${i}` + (i === depth - 1 ? ` ${leaf}` : '')).join('\n') + '\n';

  it('estimates nesting from the source, as an upper bound', () => {
    expect(nestingTooDeep(quote(MAX_NESTING, 'x'))).toBe(false);
    expect(nestingTooDeep(quote(MAX_NESTING + 1, 'x'))).toBe(true);
    expect(nestingTooDeep(list(MAX_NESTING, 'x'))).toBe(false);
    expect(nestingTooDeep(list(MAX_NESTING + 2, 'x'))).toBe(true);
    expect(nestingTooDeep('- - '.repeat(60) + 'x\n')).toBe(true);
    expect(nestingTooDeep('> 1. '.repeat(60) + 'x\n')).toBe(true);
    expect(nestingTooDeep('Plain text with > and - signs, 1. 2. 3.\n')).toBe(false);
    // Bare CR line endings split lines too.
    expect(nestingTooDeep('a\r' + quote(MAX_NESTING + 1, 'x'))).toBe(true);
  });

  it('ignores indentation that opens nothing', () => {
    expect(nestingTooDeep(' '.repeat(300) + '\n')).toBe(false);
    expect(nestingTooDeep(' '.repeat(210) + 'indented code\n')).toBe(false);
    expect(nestingTooDeep('-' + ' '.repeat(250) + 'x\n')).toBe(false);
  });

  it('never estimates below the parsed nesting depth', () => {
    // Random mixes of quote and list markers, indentation, tabs and blank lines.
    // xorshift32: exact in 32-bit integer arithmetic, so every bit stays random.
    let seed = 674;
    const rand = (n: number) => {
      seed ^= seed << 13;
      seed ^= seed >>> 17;
      seed ^= seed << 5;
      return (seed >>> 0) % n;
    };
    const pieces = ['> ', '- ', '* ', '1. ', '10) ', '  ', '    ', '\t', ' ', 'text ', ''];
    const parser = unified().use(remarkParse).use(remarkGfm);
    const depthOf = (node: { type: string; children?: unknown[] }): number => {
      const own = node.type === 'blockquote' || node.type === 'listItem' ? 1 : 0;
      const kids = (node.children ?? []) as { type: string }[];
      return own + Math.max(0, ...kids.map(depthOf));
    };
    const shapes = { multiline: 0, tight: 0, loose: 0 };
    for (let doc = 0; doc < 300; doc++) {
      const lines = Array.from({ length: 1 + rand(8) }, () =>
        Array.from({ length: rand(10) }, () => pieces[rand(pieces.length)]).join('') + 'x');
      const tight = rand(2) === 1;
      const md = lines.join(tight ? '\n' : '\n\n') + '\n';
      if (lines.length > 1) shapes.multiline++;
      shapes[tight ? 'tight' : 'loose']++;
      expect(nestingEstimate(md), JSON.stringify(md)).toBeGreaterThanOrEqual(depthOf(parser.parse(md)));
    }
    // The generator really mixes document shapes.
    expect(shapes.multiline).toBeGreaterThan(200);
    expect(Math.min(shapes.tight, shapes.loose)).toBeGreaterThan(100);
  });

  it('diffs a blockquote nested 3,000 levels deep without throwing', () => {
    expect(renderProseDiff(quote(3000, 'a b c'), quote(3000, 'a b d'))).toBeNull();
    expect(renderPassageDiff(quote(3000, 'a b c'), quote(3000, 'a b d'))).toBeNull();
  });

  it('still marks words in a blockquote nested up to the bound', () => {
    const { el } = render(quote(MAX_NESTING, 'a b c'), quote(MAX_NESTING, 'a b d'));
    expect(texts(el, 'del.diff-del')).toEqual(['c']);
    expect(texts(el, 'ins.diff-ins')).toEqual(['d']);
  });

  it('shows raw HTML blockquotes nested past the bound as removed + added', () => {
    const html = (text: string) => '<blockquote>'.repeat(MAX_NESTING + 20) + text + '</blockquote>'.repeat(MAX_NESTING + 20) + '\n';
    const { el } = render(html('a b c'), html('a b d'));
    expect(el.querySelectorAll('del.diff-block')).toHaveLength(1);
    expect(el.querySelectorAll('ins.diff-block')).toHaveLength(1);
    expect(el.querySelector('del.diff-block')?.textContent).toContain('a b c');
  });

  it('diffs a list nested 200 levels deep in under 300 ms of CPU time', () => {
    const [a, b] = [list(200, 'old'), list(200, 'new')];
    const start = cpuTime();
    // What Compare does: no prose diff past the bound, the source diff instead.
    expect(renderProseDiff(a, b)).toBeNull();
    const lines = lineDiff(a, b);
    expect(cpuTime() - start).toBeLessThan(300);
    expect(lines.some(l => l.type === 'added')).toBe(true);
  });
});
