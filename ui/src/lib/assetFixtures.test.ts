import { describe, expect, it } from 'vitest';
import { unified } from 'unified';
import remarkParse from 'remark-parse';
import remarkFrontmatter from 'remark-frontmatter';
import remarkGfm from 'remark-gfm';
import remarkRehype from 'remark-rehype';
import rehypeRaw from 'rehype-raw';
import rehypeSanitize from 'rehype-sanitize';
import { rewriteRelativeUrls, sanitizeSchema } from './markdown';
import fixtureRaw from '../../../spec/fixtures/assets.json?raw';

// Shared with crates/verso-core/tests/asset_fixtures.rs: the images that this page shows
// have to be those that `verso commit` records, or a revision lacks an image.

interface Case {
  id: string;
  content: string;
  assetsDirs: string[];
  /** The paths of the HEAD revision's entries. */
  headPaths?: string[];
  expected: { paths: string[] };
}
const { cases } = JSON.parse(fixtureRaw) as { cases: Case[] };

// Where the page differs, with what it shows instead.
const differences: Record<string, string[]> = {
  // Recorded without being shown here, which does no harm.
  // micromark ends a value without quotes at a `/`, so it takes this tag for text.
  'html/unquoted': [],
  // Sanitizing removes <video> and <audio>.
  'html/media': [],
  // The document's address is put before a value as it is, with its spaces.
  'html/value': ['assets/cd.png', 'assets/e.png'],
  // Browsers read `&#150;` as Windows-1252, and any number of digits.
  'html/numeric-references': ['assets/AB.png', 'assets/c–.png', 'assets/dA.png'],
  // micromark wants a label after `[`, or takes the reference for text.
  'image/before-bracket': [],
  // A footnote is shown only if something refers to it.
  'image/unused-footnote': [],

  // Shown if there is such a file, but no revision can have the path. A commit warns.
  // Browsers resolve `..`, unless its slash is encoded.
  'path/parent': ['assets/../x.png', 'assets/x.png'],
  'path/forbidden-characters': ['assets/a\nb.png', 'assets/a:b.png', 'assets/a\\b.png'],
};

// As DocumentView renders, up to sanitizing.
const processor = unified()
  .use(remarkParse)
  .use(remarkFrontmatter, ['yaml', 'toml'])
  .use(remarkGfm)
  .use(remarkRehype, { allowDangerousHtml: true })
  .use(rehypeRaw)
  .use(rewriteRelativeUrls('/d/doc'))
  .use(rehypeSanitize, sanitizeSchema);

/** The files of the document that the page asks for, as the server reads their addresses. */
function shownImages(markdown: string): string[] {
  const paths = new Set<string>();
  const visit = (node: any) => {
    if (node.tagName === 'img' && typeof node.properties.src === 'string') {
      const url = new URL(node.properties.src, 'http://verso.invalid/d/doc');
      const path = decode(url.pathname.replace(/^\/(d\/doc\/)?/, ''));
      if (url.host === 'verso.invalid' && path !== null) paths.add(path);
    }
    node.children?.forEach(visit);
  };
  visit(processor.runSync(processor.parse(markdown)));
  return [...paths];
}

/** Whether `path` is an asset of the case's document. An absolute one never is. */
function isAsset(path: string, { assetsDirs, headPaths = [] }: Case): boolean {
  const withSlashes = (path: string) =>
    path
      .split('/')
      .filter(s => s && s !== '.')
      .map(s => `${s}/`)
      .join('');
  const headDirs = headPaths.filter(p => p.includes('/')).map(p => p.slice(0, p.lastIndexOf('/')));
  const dirs = [...assetsDirs, ...headDirs].map(withSlashes).filter(dir => dir !== '');
  const spelled = withSlashes(path);
  const isInDir = dirs.some(dir => spelled.startsWith(dir) && spelled !== dir);
  const isInHead = headPaths.some(p => withSlashes(p) === spelled);
  return !path.startsWith('/') && (isInHead || isInDir);
}

/** `path` percent-decoded once, or null if it isn't UTF-8 then, which the server refuses. */
function decode(path: string): string | null {
  try {
    // A `%` that begins no encoding stands for itself.
    return decodeURIComponent(path.replace(/%(?![0-9a-f]{2})/gi, '%25'));
  } catch {
    return null;
  }
}

describe('shared asset fixture (spec/fixtures/assets.json)', () => {
  it('has a case for each difference', () => {
    const ids = cases.map(c => c.id);
    expect(ids).toEqual(expect.arrayContaining(Object.keys(differences)));
  });

  it.each(cases)('$id', testCase => {
    const shown = shownImages(testCase.content).filter(path => isAsset(path, testCase));
    const expected = differences[testCase.id] ?? testCase.expected.paths;
    expect(shown.sort()).toEqual([...expected].sort());
  });
});
