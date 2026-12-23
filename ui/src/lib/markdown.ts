// Markdown → HTML pieces shared by the document view and the Compare prose view.
import { defaultSchema, type Options as SanitizeSchema } from 'rehype-sanitize';

export const headingAnchorOptions = {
  behavior: 'prepend' as const,
  content: {
    type: 'element' as const,
    tagName: 'span',
    properties: { ariaHidden: 'true' },
    children: [{ type: 'text' as const, value: '#' }],
  },
  properties: {
    className: ['heading-anchor'],
    ariaLabel: 'Permalink to this heading',
  },
};

const HEADING_TAGS = new Set(['h1', 'h2', 'h3', 'h4', 'h5', 'h6']);

// Rehype plugin, run after sanitizing: take each heading's '#' permalink out of
// the tab order. One Tab stop per heading buried the document's other controls
//; the link still works with a mouse, and the selection tooltip's
// "Copy link" and the outline reach headings from the keyboard.
export function headingAnchorsOutOfTabOrder() {
  return (tree: any) => {
    const visit = (node: any) => {
      if (node.type === 'element' && HEADING_TAGS.has(node.tagName)) {
        const first = node.children?.[0];
        const cls = first?.properties?.className;
        if (first?.tagName === 'a' && Array.isArray(cls) && cls.includes('heading-anchor')) {
          first.properties.tabIndex = -1;
        }
        return;
      }
      node.children?.forEach(visit);
    };
    visit(tree);
  };
}

/** A URL relative to the document: no scheme, not rooted, not query- or fragment-only. */
function isRelativeUrl(url: unknown): url is string {
  return typeof url === 'string' && url !== '' && !/^[a-z][a-z0-9+.-]*:/i.test(url) && !/^[/#?]/.test(url);
}

/**
 * Where a document's relative URLs resolve. A string is the URL prefix of a hosted
 * document, or '' to leave them alone. `verso serve` names documents by local ID, so
 * it also needs the document's path within the served directory to follow `../`.
 */
export type LinkBase = string | { prefix: string; path: string };

function rewriteUrl(url: string, attr: string, base: LinkBase): string {
  const link = url.replace(/^(\.\/)+/, '');
  if (typeof base === 'string') {
    // The hosted server reads `/d/{doc_id}/other.md` and `/d/{doc_id}/other` as the document
    // itself, so a link to another document can't be expressed: leave it as written.
    const name = link.split(/[?#]/, 1)[0].split('/').pop() ?? '';
    if (attr === 'href' && (!name.includes('.') || /\.md$/i.test(name))) return url;
    return `${base}/${link}`;
  }
  if (!link.split(/[?#]/, 1)[0].split('/').includes('..')) return `${base.prefix}/${link}`;
  // The browser would climb out of `/d/<id>`, not out of the document's directory:
  // climb here, to a path within the served directory, which the server also accepts.
  const [, path, rest] = /^([^?#]*)(.*)$/s.exec(link)!;
  const parts = base.path.split('/').slice(0, -1).map(encodeURIComponent);
  for (const part of path.split('/')) {
    if (part === '..') parts.pop();
    else if (part !== '.') parts.push(part);
  }
  return `/d/${parts.join('/')}${rest}`;
}

// Rehype plugin: prefix relative src and href attributes (images, links) with the
// document's URL prefix (`docBase`), so they resolve against it when the document is
// served under one like /d/{doc_id}.
// srcset attributes are not rewritten (rehype-sanitize strips them by default).
export function rewriteRelativeUrls(base: LinkBase | (() => LinkBase)) {
  return () => (tree: any) => {
    const at = typeof base === 'function' ? base() : base;
    if (!at) return;
    function visit(node: any) {
      if (node.type === 'element') {
        for (const attr of ['src', 'href']) {
          const url = node.properties?.[attr];
          if (isRelativeUrl(url)) node.properties[attr] = rewriteUrl(url, attr, at);
        }
      }
      if (node.children) {
        for (const child of node.children) visit(child);
      }
    }
    visit(tree);
  };
}

/**
 * A src fetched from somewhere other than this server. Resolved with the URL parser,
 * as the browser would, so spellings it normalizes (`\\host/x`, `/\host`, tabs or
 * newlines inside `//`, mixed-case schemes) can't pass for relative. Anything that
 * doesn't parse counts as remote. `http:host/x` is relative to an http page and remote to
 * an https one, so only what is on this server for both is taken for that.
 */
export function isRemote(src: unknown): boolean {
  if (typeof src !== 'string') return false;
  return ['http:', 'https:'].some(protocol => {
    try {
      // Stands in for this server; `.invalid` never resolves.
      const url = new URL(src, `${protocol}//verso.invalid/d/doc/`);
      return url.protocol !== protocol || url.host !== 'verso.invalid';
    } catch {
      return true;
    }
  });
}

/** `src` with `parameter` in its query, unless it already names a revision itself. */
function withParameter(src: string, parameter: string): string {
  const [, path, query = '', fragment = ''] = /^([^?#]*)(\?[^#]*)?(#.*)?$/s.exec(src)!;
  if (!path || new URLSearchParams(query).has('rev')) return src;
  return `${path}${query ? `${query}&` : '?'}${parameter}${fragment}`;
}

/** `src` without scheme and host if they are this page's own, else as it is. */
function withoutOwnOrigin(src: string): string {
  if (!isRemote(src)) return src;
  try {
    const url = new URL(src, window.location.href);
    const path = url.pathname + url.search + url.hash;
    // The path of `http://this//other/x` alone would name another host.
    return url.origin === window.location.origin && !isRemote(path) ? path : src;
  } catch {
    return src;
  }
}

/**
 * Rehype plugin, run before `rewriteRelativeUrls`: add `parameter()` (see `imageParameter`),
 * if it isn't empty, to the addresses of the images on this server. With `rev=<rev_id>`, an
 * image that the revision didn't record fails to load, rather than showing the file as it
 * is now (protocol §5.6).
 *
 * A revision's own images are asked for below `base()`, the document's address (see
 * `revisionImageBase`). That goes for `/assets/a.png` too, which `verso commit` records as
 * `assets/a.png`: the server's root may be another document's, without this revision.
 */
export function addImageParameter(parameter: () => string, base: () => LinkBase) {
  return () => (tree: any) => {
    const added = parameter();
    if (!added) return;
    const ofRevision = added.startsWith('rev=');
    function visit(node: any) {
      const src = node.properties?.src;
      const own = node.tagName === 'img' && typeof src === 'string' ? withoutOwnOrigin(src) : null;
      if (own !== null && !isRemote(own)) {
        let named = withParameter(own, added);
        if (named === own) named = src;
        else if (ofRevision) {
          // `./` and not nothing, so that what follows can't become a scheme or a host.
          named = named.replace(/^\/(?!d\/)/, './');
          if (isRelativeUrl(named)) named = rewriteUrl(named, 'src', base());
        }
        node.properties.src = named;
      }
      // A <picture>'s alternatives (srcset) aren't recorded in revisions: show its <img>.
      if (ofRevision && node.children) node.children = node.children.filter((c: any) => c.tagName !== 'source');
      node.children?.forEach(visit);
    }
    visit(tree);
  };
}

/** Rehype plugin: record each element's source range in data-source-start and -end. */
export function addSourcePositions() {
  return (tree: any) => {
    function visit(node: any) {
      if (node.position && node.type === 'element') {
        if (!node.properties) node.properties = {};
        node.properties['data-source-start'] = node.position.start.offset;
        node.properties['data-source-end'] = node.position.end.offset;
      }
      node.children?.forEach(visit);
    }
    visit(tree);
  };
}

/**
 * Rehype plugin, run after sanitizing: puts each list item's checkbox in a
 * `<label class="task-check">`, which gives it a hit area larger than the box. Whether
 * a box can be clicked is decided once rendered (see taskBoxes.ts).
 */
export function wrapTaskCheckboxes() {
  return (tree: any) => {
    // Only a task item's first checkbox can be its marker (see markerOf in
    // taskBoxes.ts); one written as HTML anywhere else stays as it is.
    function visit(node: any, item: { wrapped: boolean } | null) {
      if (!node.children) return;
      node.children = node.children.map((child: any) => {
        if (child.type !== 'element') return child;
        if (child.tagName === 'label') return child;
        if (item && !item.wrapped && child.tagName === 'input' && child.properties?.type === 'checkbox') {
          item.wrapped = true;
          return { type: 'element', tagName: 'label', properties: { className: ['task-check'] }, children: [child] };
        }
        const isTask = child.tagName === 'li' && child.properties?.className?.includes?.('task-list-item');
        visit(child, child.tagName === 'li' ? (isTask ? { wrapped: false } : null) : item);
        return child;
      });
    }
    visit(tree, null);
  };
}

// Remove 'id' from clobber list so rehype-slug ids aren't prefixed with 'user-content-',
// which would break heading anchor href="#slug" links. Verso documents are author-controlled.
const existingAAttrs = (defaultSchema.attributes?.a ?? []).filter(
  (e: unknown) => !(Array.isArray(e) && e[0] === 'className'),
);
const existingClassNames = (defaultSchema.attributes?.a ?? [])
  .filter((e: unknown): e is string[] => Array.isArray(e) && e[0] === 'className')
  .flatMap(e => e.slice(1));

// Only allow id on heading elements (for rehype-slug), not on all elements.
// Remove 'id' from clobber so heading ids aren't prefixed with 'user-content-'.
const headingIdAttr = ['id'];
export const sanitizeSchema: SanitizeSchema = {
  ...defaultSchema,
  clobber: (defaultSchema.clobber ?? []).filter((k: string) => k !== 'id'),
  attributes: {
    ...defaultSchema.attributes,
    '*': [
      ...(defaultSchema.attributes?.['*'] || []),
      'data-source-start',
      'data-source-end',
    ],
    h1: headingIdAttr,
    h2: headingIdAttr,
    h3: headingIdAttr,
    h4: headingIdAttr,
    h5: headingIdAttr,
    h6: headingIdAttr,
    a: [
      ...existingAAttrs,
      'href',
      'ariaLabel',
      ['className', ...existingClassNames, 'heading-anchor'] as [string, ...string[]],
    ],
    span: [
      ...(defaultSchema.attributes?.span ?? []),
      'ariaHidden',
    ],
  },
};


// Compare prose view: allow the diff marker classes (and a tooltip) on <ins>/<del>.
const diffMarkAttrs: (string | [string, ...string[]])[] = [['className', 'diff-ins', 'diff-del', 'diff-block', 'diff-format', 'diff-after-del'], 'title'];
export const diffSanitizeSchema: SanitizeSchema = {
  ...sanitizeSchema,
  attributes: {
    ...sanitizeSchema.attributes,
    ins: diffMarkAttrs,
    del: diffMarkAttrs,
  },
};

// Text blocks take their direction from their own text with dir="auto": a Hebrew or
// Arabic paragraph is right-aligned and wraps from the right, and a mixed paragraph
// follows its first strong character. Code blocks are left out: code reads left to
// right whatever language its comments are in.
const DIR_AUTO_TAGS = new Set([
  'p', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'td', 'th', 'dt', 'figcaption', 'summary',
]);

// Elements that can hold those blocks. dir="auto" here wouldn't work: it skips
// descendants that set their own dir, so a list of Hebrew items, or an item of a loose
// list (its text is in a <p>), would still resolve to ltr and put the markers and
// padding on the wrong side. They get the direction of their first strong character
// instead, which is what dir="auto" would find without the skipping.
// A table's direction sets its column order, so an all-Hebrew table starts on the right.
const DIR_CONTAINER_TAGS = new Set(['ul', 'ol', 'li', 'blockquote', 'dl', 'dd', 'table']);

/** A container: a list or quote, or the Compare view's mark around a whole block. */
function isDirContainer(node: any): boolean {
  if (DIR_CONTAINER_TAGS.has(node.tagName)) return true;
  const cls = node.properties?.className;
  return (node.tagName === 'ins' || node.tagName === 'del') && Array.isArray(cls) && cls.includes('diff-block');
}

// Strong characters, as dir="auto" finds them (bidi classes L, R and AL). JavaScript
// regexes have no Bidi_Class property, so this works from scripts: a character of a
// right-to-left script is R or AL unless it is a mark, a digit, a format character or
// one of the Arabic number signs; other letters are L. A few R/AL characters outside
// those scripts are listed: RLM, ALM, the Arabic semicolon and question mark, and
// the tatweel (U+0640).
// Scripts are limited to ones every engine with \p{Script} knows (Unicode 9 and
// earlier): an unknown script name is a SyntaxError that would stop the module loading.
const CANDIDATE =
  /[\p{L}\u200E\u200F\u061B\u061C\u061F\u0640\p{Script=Hebrew}\p{Script=Arabic}\p{Script=Syriac}\p{Script=Thaana}\p{Script=Nko}\p{Script=Samaritan}\p{Script=Mandaic}\p{Script=Adlam}]/gu;
const RTL_SCRIPT =
  /[\p{Script=Hebrew}\p{Script=Arabic}\p{Script=Syriac}\p{Script=Thaana}\p{Script=Nko}\p{Script=Samaritan}\p{Script=Mandaic}\p{Script=Adlam}]/u;
const NOT_STRONG = /[\p{M}\p{N}\p{Cf}\u0609\u060A\u066A-\u066C]/u;

/** The direction of the first strong character in `text`, or null if it has none. */
function textDir(text: string): 'rtl' | 'ltr' | null {
  CANDIDATE.lastIndex = 0;
  for (let m = CANDIDATE.exec(text); m; m = CANDIDATE.exec(text)) {
    const ch = m[0];
    if (ch === '\u200E') return 'ltr';
    if (ch === '\u200F' || ch === '\u061B' || ch === '\u061C' || ch === '\u061F' || ch === '\u0640') return 'rtl';
    if (RTL_SCRIPT.test(ch)) {
      if (!NOT_STRONG.test(ch)) return 'rtl';
    } else if (!NOT_STRONG.test(ch)) {
      return 'ltr';
    }
  }
  return null;
}

/** 'rtl' or 'ltr' from the first strong character in `node`'s text, skipping code. */
function firstStrongDir(node: any): 'rtl' | 'ltr' | null {
  if (node.type === 'text') return textDir(node.value);
  if (node.type === 'element' && (node.tagName === 'pre' || node.tagName === 'code')) return null;
  if (node.type === 'element' && (node.properties?.dir === 'rtl' || node.properties?.dir === 'ltr')) {
    return node.properties.dir;
  }
  for (const child of node.children ?? []) {
    const dir = firstStrongDir(child);
    if (dir) return dir;
  }
  return null;
}

/**
 * Rehype plugin: gives text blocks dir="auto", their containers (lists, quotes, tables)
 * the direction of their first strong character, and code ltr. An element the author
 * gave a dir (in raw HTML) is left alone with everything inside it: a dir added below it
 * would override its scope, and dir="auto" skips descendants that have a dir, so an
 * added one would also hide their text from it.
 */
export function addDirAuto() {
  return (tree: any) => {
    function visit(node: any) {
      if (node.type === 'element' && node.properties?.dir != null) return;
      if (node.type === 'element') {
        if (DIR_AUTO_TAGS.has(node.tagName)) {
          if (!node.properties) node.properties = {};
          node.properties.dir = 'auto';
        } else if (node.tagName === 'pre' || node.tagName === 'code') {
          // Code reads left to right; without this it would inherit an RTL block's direction.
          if (!node.properties) node.properties = {};
          node.properties.dir = 'ltr';
        } else if (isDirContainer(node)) {
          const dir = firstStrongDir(node);
          if (dir) {
            if (!node.properties) node.properties = {};
            node.properties.dir = dir;
          }
        }
      }
      if (node.children) {
        for (const child of node.children) visit(child);
      }
    }
    visit(tree);
  };
}

/**
 * Rehype plugin, run after sanitizing and after addDirAuto: puts each table in a
 * scroll container, `<div class="table-scroll" tabindex="0" role="region"
 * aria-label="Table N">`, so a table wider than the column scrolls inside it while
 * the table itself keeps `display: table` (a `display: block` table loses its table
 * semantics in some screen readers). The tab stop lets keyboard users scroll it, and
 * the number keeps each region's name unique. A table inside another table (raw HTML)
 * scrolls with the outer one and isn't wrapped. The wrapper has no source range, so
 * comment anchoring sees only the table. It takes the table's direction, so an RTL
 * table starts scrolled to its first column.
 */
/**
 * The direction `dir="auto"` resolves to on `node`: its first strong character,
 * skipping descendants that set their own dir (and text the browser doesn't count),
 * or ltr when it has none.
 */
function autoDir(node: any): 'rtl' | 'ltr' {
  const AUTO_SKIP = new Set(['script', 'style', 'textarea', 'bdi']);
  function find(n: any): 'rtl' | 'ltr' | null {
    if (n.type === 'text') return textDir(n.value);
    for (const child of n.children ?? []) {
      if (child.type === 'element' && (child.properties?.dir != null || AUTO_SKIP.has(child.tagName))) continue;
      const d = find(child);
      if (d) return d;
    }
    return null;
  }
  return find(node) ?? 'ltr';
}

/**
 * The direction for a table's scroller: the table's own (rtl or ltr, or what an
 * author's dir="auto" resolves to), or none, so it inherits like the table does.
 * Copying "auto" wouldn't work: dir="auto" on the wrapper skips the table, which has
 * its own dir.
 */
function scrollerDir(table: any): 'rtl' | 'ltr' | null {
  const dir = typeof table.properties?.dir === 'string' ? table.properties.dir.toLowerCase() : null;
  if (dir === 'rtl' || dir === 'ltr') return dir;
  if (dir === 'auto') return autoDir(table);
  return null;
}

export function wrapTables() {
  return (tree: any) => {
    let count = 0;
    function visit(node: any) {
      if (!node.children) return;
      node.children = node.children.map((child: any) => {
        if (child.type !== 'element') return child;
        if (child.tagName !== 'table') {
          visit(child);
          return child;
        }
        const dir = scrollerDir(child);
        return {
          type: 'element',
          tagName: 'div',
          properties: {
            className: ['table-scroll'],
            tabIndex: 0,
            role: 'region',
            ariaLabel: `Table ${++count}`,
            ...(dir ? { dir } : {}),
          },
          children: [child],
        };
      });
    }
    visit(tree);
  };
}
