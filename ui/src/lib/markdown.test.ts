import { describe, expect, it } from 'vitest';
import { unified } from 'unified';
import remarkParse from 'remark-parse';
import remarkFrontmatter from 'remark-frontmatter';
import remarkGfm from 'remark-gfm';
import remarkRehype from 'remark-rehype';
import rehypeRaw from 'rehype-raw';
import rehypeSanitize from 'rehype-sanitize';
import rehypeStringify from 'rehype-stringify';
import rehypeSlug from 'rehype-slug';
import rehypeAutolinkHeadings from 'rehype-autolink-headings';
import { addDirAuto, addImageParameter, headingAnchorOptions, headingAnchorsOutOfTabOrder, rewriteRelativeUrls, sanitizeSchema, wrapTables, type LinkBase } from './markdown';
import { renderPassage, renderPassageDiff, renderProseDiff } from './proseDiff';

// Stands in for DocumentView's addSourcePositions, which runs before addDirAuto.
function markSourcePositions() {
  return (tree: any) => {
    const visit = (node: any) => {
      if (node.type === 'element' && node.position) {
        node.properties['data-source-start'] = node.position.start.offset;
        node.properties['data-source-end'] = node.position.end.offset;
      }
      node.children?.forEach(visit);
    };
    visit(tree);
  };
}

const processor = unified()
  .use(remarkParse)
  .use(remarkGfm)
  .use(remarkRehype, { allowDangerousHtml: true })
  .use(rehypeRaw)
  .use(rehypeSanitize, sanitizeSchema)
  .use(addDirAuto)
  .use(rehypeStringify);
const render = (md: string) => String(processor.processSync(md));

describe('addDirAuto', () => {
  it('sets dir="auto" on text blocks and keeps it through sanitizing', () => {
    const html = render('# שלום\n\nمرحبا بالعالم\n\n- item\n\n| a |\n|---|\n| b |\n');
    expect(html).toContain('<h1 dir="auto">');
    expect(html).toContain('<p dir="auto">مرحبا بالعالم</p>');
    expect(html).toContain('<li dir="ltr">');
    expect(html).toContain('<th dir="auto">');
    expect(html).toContain('<td dir="auto">');
  });

  // dir="auto" on a container would skip its dir="auto" children and resolve to ltr.
  it('gives lists and quotes the direction of their first strong character', () => {
    expect(render('- 1. שלום\n- English\n')).toContain('<ul dir="rtl">');
    expect(render('1. English\n2. שלום\n')).toContain('<ol dir="ltr">');
    expect(render('> **«مرحبا»** world\n')).toContain('<blockquote dir="rtl">');
    expect(render('> `שלום` hello\n')).toContain('<blockquote dir="ltr">');
    expect(render('- 123\n')).toContain('<ul>');
  });

  it('skips digits and punctuation to find the first strong character', () => {
    expect(render('- ١٢٣ hello\n')).toContain('<ul dir="ltr">');
    expect(render('- 42. «שלום»\n')).toContain('<ul dir="rtl">');
    expect(render('> \u200Fhello\n')).toContain('<blockquote dir="rtl">');
    expect(render('- 𞤀𞤁 Adlam\n')).toContain('<ul dir="rtl">');
  });

  it('gives each item of a mixed list its own direction', () => {
    const html = render('- שלום\n- hello\n');
    expect(html).toContain('<ul dir="rtl">');
    expect(html).toContain('<li dir="rtl">שלום</li>');
    expect(html).toContain('<li dir="ltr">hello</li>');
  });

  // A loose list's item holds a <p dir="auto">, which dir="auto" on the item would skip.
  it('gives an item of a loose list the direction of its paragraph', () => {
    const html = render('- שלום\n\n- hello\n');
    expect(html).toContain('<li dir="rtl">\n<p dir="auto">שלום</p>');
  });

  it('orders a table\'s columns by its first strong character', () => {
    expect(render('| שם | ערך |\n|---|---|\n| א | ב |\n')).toContain('<table dir="rtl">');
    expect(render('| 1 | name |\n|---|---|\n| 2 | x |\n')).toContain('<table dir="ltr">');
  });

  it('ignores HTML the sanitizer removes', () => {
    expect(render('- <script>English</script> שלום\n')).toContain('<li dir="rtl">');
    expect(render('> <style>p{}</style><b>English</b> שלום\n')).toContain('<blockquote dir="ltr">');
  });

  it('keeps source positions', () => {
    const md = '> שלום\n\n- a\n';
    const html = String(unified()
      .use(remarkParse)
      .use(remarkRehype)
      .use(markSourcePositions)
      .use(rehypeSanitize, sanitizeSchema)
      .use(addDirAuto)
      .use(rehypeStringify)
      .processSync(md));
    expect(html).toContain('<blockquote data-source-start="0" data-source-end="6" dir="rtl">');
    expect(html).toContain('<p data-source-start="2" data-source-end="6" dir="auto">');
    expect(html).toContain('<li data-source-start="8" data-source-end="11" dir="ltr">');
  });

  it('keeps code ltr inside RTL blocks and leaves other inline elements alone', () => {
    const html = render('> ```\n> שלום;\n> ```\n>\n> שלום `a = b;` [קישור](https://example.com)\n');
    expect(html).toContain('<blockquote dir="rtl">');
    expect(html).toContain('<pre dir="ltr"><code dir="ltr">');
    expect(html).toContain('<code dir="ltr">a = b;</code>');
    expect(html).toContain('<a href="https://example.com">');
  });

  it('counts R-class punctuation as strong, as dir="auto" does', () => {
    // U+0640 ARABIC TATWEEL is AL (and in the Common script).
    expect(render('- \u0640مرحبا\n')).toContain('<ul dir="rtl">');
    // U+05BE HEBREW PUNCTUATION MAQAF is bidi class R.
    expect(render('- \u05BEEnglish\n')).toContain('<ul dir="rtl">');
    // U+061F ARABIC QUESTION MARK is AL (and in the Common script).
    expect(render('- \u061F English\n')).toContain('<ul dir="rtl">');
    // Hebrew points and Arabic-Indic digits are weak.
    expect(render('- \u05B0\u0661 English\n')).toContain('<ul dir="ltr">');
  });

  it('leaves everything inside an author-set dir alone', () => {
    const fixed = render('<ul dir="rtl"><li>English</li></ul>\n');
    expect(fixed).toContain('<ul dir="rtl"><li>English</li></ul>');
    const auto = render('<blockquote dir="auto"><p>שלום</p><pre><code>x</code></pre></blockquote>\n');
    expect(auto).toContain('<blockquote dir="auto"><p>שלום</p><pre><code>x</code></pre></blockquote>');
  });

  it('keeps a dir the author set in raw HTML', () => {
    expect(render('<p dir="ltr">שלום</p>\n')).toContain('<p dir="ltr">');
  });
});

describe('renderPassage direction', () => {
  it('keeps a heading\'s direction when the preview turns it into a div', () => {
    expect(renderPassage('# שלום\n')).toContain('<div class="preview-heading preview-h1" dir="auto">');
  });
});

describe('renderProseDiff direction', () => {
  it('sets dir="auto" on blocks in the Compare prose view', () => {
    const html = renderProseDiff('שלום\n', 'שלום עולם\n', '')?.html ?? '';
    expect(html).toMatch(/<p dir="auto"/);
  });

  it('gives a mark around a whole added block the block\'s direction', () => {
    const html = renderProseDiff('Intro\n', 'Intro\n\nשלום עולם\n', '')?.html ?? '';
    expect(html).toContain('<ins class="diff-block" dir="rtl"><p dir="auto">');
  });
});

describe('headingAnchorsOutOfTabOrder', () => {
  const withAnchors = unified()
    .use(remarkParse)
    .use(remarkRehype, { allowDangerousHtml: true })
    .use(rehypeRaw)
    .use(rehypeSlug)
    .use(rehypeAutolinkHeadings, headingAnchorOptions)
    .use(rehypeSanitize, sanitizeSchema)
    .use(headingAnchorsOutOfTabOrder)
    .use(rehypeStringify);

  it('takes heading permalinks out of the tab order, leaving other links', () => {
    const html = String(withAnchors.processSync('# Title\n\n## Part\n\nSee [a link](https://example.com).\n'));
    expect(html.match(/class="heading-anchor"[^>]*tabindex="-1"/g)).toHaveLength(2);
    expect(html).toContain('<a href="https://example.com">a link</a>');
  });
});

describe('wrapTables', () => {
  // Same order as DocumentView: source positions, sanitize, direction, then wrap.
  const wrapped = unified()
    .use(remarkParse)
    .use(remarkGfm)
    .use(remarkRehype, { allowDangerousHtml: true })
    .use(rehypeRaw)
    .use(markSourcePositions)
    .use(rehypeSanitize, sanitizeSchema)
    .use(addDirAuto)
    .use(wrapTables)
    .use(rehypeStringify);
  const renderWrapped = (md: string) => String(wrapped.processSync(md));

  it('puts each table in a focusable, labelled scroll region with no source range', () => {
    const md = 'Intro\n\n| a | b |\n|---|---|\n| 1 | 2 |\n';
    const html = renderWrapped(md);
    expect(html).toContain(
      '<div class="table-scroll" tabindex="0" role="region" aria-label="Table 1" dir="ltr"><table data-source-start="7" data-source-end="',
    );
    expect(html.match(/table-scroll/g)).toHaveLength(1);
    expect(html).toMatch(/<\/table><\/div>/);
  });

  it('gives the wrapper an RTL table\'s direction', () => {
    expect(renderWrapped('| שם | ערך |\n|---|---|\n| א | ב |\n')).toMatch(/aria-label="Table 1" dir="rtl"><table [^>]*dir="rtl"/);
  });

  it('gives the wrapper the direction an author\'s dir="auto" table resolves to', () => {
    const rtl = renderWrapped('<table dir="auto"><tr><td>1</td><td>שלום</td><td>world</td></tr></table>\n');
    expect(rtl).toMatch(/aria-label="Table 1" dir="rtl"><table dir="auto"/);
    // Text inside an element with its own dir doesn't count, as for dir="auto".
    const ltr = renderWrapped('<table dir="auto"><tr><td><span dir="rtl">שלום</span></td><td>world</td></tr></table>\n');
    expect(ltr).toMatch(/aria-label="Table 1" dir="ltr"><table dir="auto"/);
  });

  it('lets the wrapper of a table without a dir inherit, like the table', () => {
    const html = renderWrapped('<div dir="rtl"><table><tr><td>x</td></tr></table></div>\n');
    expect(html).toContain('<div class="table-scroll" tabindex="0" role="region" aria-label="Table 1"><table data-source-start');
  });

  it('wraps a table nested in raw HTML or a list', () => {
    const html = renderWrapped('<div>\n\n| a |\n|---|\n| b |\n\n</div>\n\n- item\n\n  | c |\n  |---|\n  | d |\n');
    expect(html.match(/<div class="table-scroll"[^>]*><table/g)).toHaveLength(2);
    expect(html).toContain('aria-label="Table 1"');
    expect(html).toContain('aria-label="Table 2"');
  });

  it('leaves a table inside another table to scroll with it', () => {
    const html = renderWrapped('<table><tr><td><table><tr><td>x</td></tr></table></td></tr></table>\n');
    expect(html.match(/table-scroll/g)).toHaveLength(1);
  });

  it('wraps tables in the Compare view but not in suggestion previews', () => {
    const md = '| a |\n|---|\n| b |\n';
    expect(renderProseDiff(md, md.replace('b', 'c'), '')?.html).toContain('<div class="table-scroll"');
    expect(renderPassage(md)).not.toContain('table-scroll');
    expect(renderPassageDiff(md, md.replace('b', 'c'))?.html).not.toContain('table-scroll');
  });
});

// `verso validate` (rule V-02) and the server's source view compute heading
// IDs with verso_core::slug. These cases are pinned the same way in
// crates/verso-core/src/slug.rs; if rehype-slug or github-slugger changes
// its rule, update both.
describe('heading ids agree with verso-core', () => {
  const ids = (md: string): string[] => {
    const p = unified()
      .use(remarkParse)
      .use(remarkFrontmatter, ['yaml', 'toml'])
      .use(remarkGfm)
      .use(remarkRehype, { allowDangerousHtml: true })
      .use(rehypeRaw)
      .use(rehypeSlug)
      .use(rehypeSanitize, sanitizeSchema);
    const out: string[] = [];
    const visit = (n: any) => {
      if (n.type === 'element' && /^h[1-6]$/.test(n.tagName)) out.push(n.properties.id);
      n.children?.forEach(visit);
    };
    visit(p.runSync(p.parse(md)));
    return out;
  };

  it('suffixes duplicates and keeps counting past collisions', () => {
    expect(ids('# Setup\n\n## Setup\n\n### Setup\n')).toEqual(['setup', 'setup-1', 'setup-2']);
    expect(ids('# A\n# A\n# A 1\n')).toEqual(['a', 'a-1', 'a-1-1']);
  });

  it('turns each space around dropped punctuation into a dash', () => {
    expect(ids('# C++ & Rust\n\n# Foo — Bar\n\n# v1.0 release\n')).toEqual(['c--rust', 'foo--bar', 'v10-release']);
  });

  it('keeps letters, marks and decimal/letter numbers, drops other numbers and symbols', () => {
    expect(ids('# ① x\n\n# Café ☕ ½\n\n# Ⅻ ५\n')).toEqual(['-x', 'café--', 'ⅻ-५']);
  });

  it('gives all-symbol headings an empty id, then -1', () => {
    expect(ids('# 🦀\n\n# !!!\n\n# 🦀\n')).toEqual(['', '-1', '-2']);
  });

  it('keeps every space, including runs and the one after an image', () => {
    expect(ids('# a  b\n\n# x ![i](i.png) y\n\n# ![logo](l.png) Verso\n')).toEqual(['a--b', 'x--y', '-verso']);
  });

  it('keeps raw HTML heading ids outside the counter and slugs raw headings without one', () => {
    const md = '<h2 id="custom">Setup</h2>\n\n# Setup\n\n<h2>Setup</h2>\n\n'
      + "<H3 class=x id='q'>Q</H3>\n\n<div>\n<h4>Fish &amp; <em>Chips</em></h4>\n</div>\n\n# custom\n";
    expect(ids(md)).toEqual(['custom', 'setup', 'setup-1', 'q', 'fish--chips', 'custom']);
  });

  it('ignores headings in HTML comments and id= inside other attributes', () => {
    expect(ids('<!-- <h2>Setup</h2> -->\n\n# Setup\n')).toEqual(['setup']);
    expect(ids('<h2 title="see id=x">Real</h2>\n')).toEqual(['real']);
    expect(ids('<h2>A<!--x-->B</h2>\n')).toEqual(['ab']);
    expect(ids('<div title="<h2>Ghost</h2>">Body</div>\n\n# Ghost\n')).toEqual(['ghost']);
  });

  it('counts inline code, drops line breaks, skips front matter', () => {
    expect(ids('# The `verso` CLI\n')).toEqual(['the-verso-cli']);
    expect(ids('Two\nlines\n===\n')).toEqual(['twolines']);
    expect(ids('---\ntitle: x\n---\n\n# Real\n')).toEqual(['real']);
    expect(ids('+++\ntitle = 1\n+++\n\n# Real\n')).toEqual(['real']);
  });
});

describe('rewriteRelativeUrls', () => {
  const render = (md: string, base: LinkBase | (() => LinkBase)) =>
    String(unified().use(remarkParse).use(remarkRehype).use(rewriteRelativeUrls(base)).use(rehypeStringify).processSync(md));

  it('resolves relative images and links against the document', () => {
    expect(render('![a](./img/a.png) [b](assets/b.pdf)', '/d/abc')).toBe(
      '<p><img src="/d/abc/img/a.png" alt="a"> <a href="/d/abc/assets/b.pdf">b</a></p>');
  });

  it('leaves hosted links to other documents as written', () => {
    // The server would answer /d/abc/other.md with abc itself.
    expect(render('[a](other.md) [b](other#x)', '/d/abc')).toBe('<p><a href="other.md">a</a> <a href="other#x">b</a></p>');
  });

  it('climbs out of a local document\'s own directory for ../', () => {
    const at = { prefix: '/d/id', path: 'a/b c/spec' };
    expect(render('![i](../assets/x.png)', at)).toContain('src="/d/a/assets/x.png"');
    expect(render('![i](../../assets/x.png)', at)).toContain('src="/d/assets/x.png"');
    expect(render('[l](../other.md#h)', at)).toContain('href="/d/a/other.md#h"');
    expect(render('[l](x/../y.md)', at)).toContain('href="/d/a/b%20c/y.md"');
    expect(render('[l](other.md)', at)).toContain('href="/d/id/other.md"');
  });

  it('leaves absolute, fragment and external URLs alone', () => {
    for (const url of ['/x.png', '//cdn.example/x', '#heading', '?q=1', 'https://example.com', 'mailto:a@b.c']) {
      expect(render(`[a](${url})`, '/d/abc')).toBe(`<p><a href="${url}">a</a></p>`);
    }
  });

  it('reads the base at render time, and does nothing without one', () => {
    let base = '';
    const at = () => base;
    expect(render('[a](b.pdf)', at)).toContain('href="b.pdf"');
    base = '/d/abc';
    expect(render('[a](b.pdf)', at)).toContain('href="/d/abc/b.pdf"');
  });
});

describe('addImageParameter', () => {
  const render = (html: string, base: LinkBase, parameter: string) =>
    String(unified().use(remarkParse).use(remarkRehype, { allowDangerousHtml: true }).use(rehypeRaw)
      .use(addImageParameter(() => parameter, () => base)).use(rewriteRelativeUrls(base)).use(rehypeStringify).processSync(html));
  const src = (url: string, base: LinkBase = '') => /src="([^"]*)"/.exec(render(`<img src="${url}">`, base, 'rev=r1'))![1];

  it('names the revision at the address of each image on this server', () => {
    expect(src('assets/a.png')).toBe('/assets/a.png?rev=r1');
    expect(src('./assets/a.png', '/d/abc')).toBe('/d/abc/assets/a.png?rev=r1');
    expect(src('../assets/a.png', { prefix: '/d/id', path: 'x/spec' })).toBe('/d/assets/a.png?rev=r1');
    expect(src('a.svg?v=2#part')).toBe('/a.svg?v=2&#x26;rev=r1#part');
    expect(src('a.svg#part')).toBe('/a.svg?rev=r1#part');
  });

  it('asks for /assets/… below the document’s own address, as another one has the root', () => {
    // `verso commit` records it as assets/a.png, of this document.
    expect(src('/assets/a.png', '/d/abc')).toBe('/d/abc/assets/a.png?rev=r1');
    expect(src('/assets/a.png?v=2', { prefix: '/d/id', path: 'x/spec' })).toBe('/d/id/assets/a.png?v=2&#x26;rev=r1');
    expect(src('/assets/a.png')).toBe('/assets/a.png?rev=r1');
    expect(src('/http://x.example/a.png', '/d/abc')).toBe('/d/abc/http://x.example/a.png?rev=r1');
    // Already an address of a document, or of a revision.
    expect(src('/d/xyz/assets/a.png', '/d/abc')).toBe('/d/xyz/assets/a.png?rev=r1');
    expect(src('/assets/a.png?rev=r0', '/d/abc')).toBe('/assets/a.png?rev=r0');
    // The latest text's images stay where they are.
    expect(render('<img src="/assets/a.png">', '/d/abc', 'reload=1')).toContain('src="/assets/a.png?reload=1"');
  });

  it('takes an absolute address on this server for what it is', () => {
    const { origin, host } = window.location;
    expect(src(`${origin}/assets/a.png`, '/d/abc')).toBe('/d/abc/assets/a.png?rev=r1');
    expect(src(`//${host}/d/abc/assets/a.png#x`, '/d/abc')).toBe('/d/abc/assets/a.png?rev=r1#x');
    expect(src(`${origin}/assets/a.png?rev=r0`, '/d/abc')).toBe(`${origin}/assets/a.png?rev=r0`);
    // Its path alone would be an address on another server.
    expect(src(`${origin}//x.example/a.png`, '/d/abc')).toBe(`${origin}//x.example/a.png`);
    expect(render(`<img src="${origin}/assets/a.png">`, '/d/abc', 'reload=1')).toContain('src="/assets/a.png?reload=1"');
  });

  it('leaves other images, and one that names a revision itself', () => {
    for (const url of ['https://x.example/a.png', '//x.example/a.png', '/\\x.example/a.png', 'data:image/png;base64,AA', '#x', 'a.png?rev=r0']) {
      expect(src(url), url).toBe(url);
    }
  });

  it('leaves links, and shows the <img> of a <picture>', () => {
    expect(render('[a](assets/a.png)', '', 'rev=r1')).toBe('<p><a href="assets/a.png">a</a></p>');
    expect(render('<picture><source srcset="assets/dark.png"><img src="assets/a.png"></picture>', '', 'rev=r1'))
      .toBe('<p><picture><img src="/assets/a.png?rev=r1"></picture></p>');
  });

  it('changes nothing else without a revision', () => {
    const html = '<picture><source srcset="b.png"><img src="a.png"></picture>';
    expect(render(html, '', '')).toBe(`<p>${html}</p>`);
    expect(render(html, '', 'reload=1')).toBe(`<p>${html.replace('a.png', 'a.png?reload=1')}</p>`);
  });
});
