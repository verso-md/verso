import type { Mermaid, MermaidConfig } from 'mermaid';

// MathML elements KaTeX emits for `$$…$$` labels.
const MATHML_TAGS = [
  'math', 'semantics', 'annotation', 'mrow', 'mi', 'mo', 'mn', 'ms', 'mtext', 'mspace',
  'msup', 'msub', 'msubsup', 'mfrac', 'msqrt', 'mroot', 'mover', 'munder', 'munderover',
  'mtable', 'mtr', 'mtd', 'mstyle', 'mpadded', 'menclose', 'mphantom',
];

const MATHML_ATTRS = [
  'mathvariant', 'display', 'displaystyle', 'scriptlevel', 'stretchy', 'fence', 'separator',
  'lspace', 'rspace', 'accent', 'accentunder', 'encoding', 'linethickness', 'columnalign',
  'rowspacing', 'columnspacing', 'width', 'height', 'depth', 'voffset', 'minsize', 'maxsize',
  'movablelimits', 'largeop', 'symmetric', 'notation',
];

// Inline formatting that authors use in labels and that markdown labels produce.
const TEXT_TAGS = ['br', 'p', 'span', 'strong', 'em', 'b', 'i', 'u', 's', 'sub', 'sup', 'code', 'small', 'mark'];

/**
 * DOMPurify config mermaid applies to label text. `securityLevel: 'strict'`
 * still lets labels carry "safe" HTML such as `<img src>`, which fetches a
 * remote URL when a shared document is viewed, and `<a href>`. Only inline
 * formatting and MathML are kept, and no attribute that can load a resource,
 * link, or style is allowed. Other tags are dropped and their text is kept.
 */
export const MERMAID_LABEL_PURIFY = {
  ALLOWED_TAGS: [...TEXT_TAGS, ...MATHML_TAGS],
  ALLOWED_ATTR: MATHML_ATTRS,
};

/**
 * Config keys a diagram's `%%{init}%%` directive or frontmatter may not set.
 * Mermaid unions this with its default `secure` keys and removes them from
 * directives at any depth. `dompurifyConfig` would widen the label allowlist;
 * the rest end up in the diagram's CSS, where a value such as
 * `url(//tracker.example/p.png)` makes every viewer fetch a remote URL. `theme`
 * is listed so the app keeps the light/dark choice. Other string options can
 * still reach the CSS, so `neutralizeMermaidSource` also cleans the source.
 */
export const MERMAID_SECURE_KEYS = [
  'dompurifyConfig',
  'theme',
  'themeCSS',
  'themeVariables',
  'fontFamily',
  'altFontFamily',
  'fontSize',
  'actorFontFamily',
  'boundaryFontFamily',
  'componentFontFamily',
  'containerFontFamily',
  'messageFontFamily',
  'noteFontFamily',
  'personFontFamily',
  'systemFontFamily',
  'taskFontFamily',
  'titleFontFamily',
  'usecaseFontFamily',
];

/** Palette tokens (app.css) that diagram colors are drawn from. */
export const MERMAID_PALETTE_TOKENS = {
  bg: '--bg',
  bgRaised: '--bg-raised',
  bgSunken: '--bg-sunken',
  ink: '--ink',
  inkDim: '--ink-dim',
  inkGhost: '--ink-ghost',
  accentDim: '--accent-dim',
} as const;

export type MermaidPalette = Record<keyof typeof MERMAID_PALETTE_TOKENS, string>;

const HEX_COLOR = /^#(?:[0-9a-f]{3}|[0-9a-f]{6})$/i;

/**
 * Read the palette from the page's custom properties. Mermaid derives shades
 * from these with its own color parser, so only plain hex values are taken;
 * null if any token is missing or not hex, and mermaid's stock theme is used.
 */
export function readMermaidPalette(style: Pick<CSSStyleDeclaration, 'getPropertyValue'>): MermaidPalette | null {
  const out: Partial<MermaidPalette> = {};
  for (const [key, token] of Object.entries(MERMAID_PALETTE_TOKENS) as [keyof MermaidPalette, string][]) {
    const value = style.getPropertyValue(token).trim();
    if (!HEX_COLOR.test(value)) return null;
    out[key] = value;
  }
  return out as MermaidPalette;
}

/**
 * Mermaid's `base` theme variables for the paper palette: nodes on raised
 * paper with an amber edge, ink text and dim ink lines. Unset variables
 * (actors, notes, pie slices and so on) are derived by mermaid from these.
 */
export function mermaidThemeVariables(p: MermaidPalette, dark: boolean): Record<string, string | boolean> {
  return {
    darkMode: dark,
    background: p.bg,
    primaryColor: p.bgRaised,
    primaryBorderColor: p.accentDim,
    primaryTextColor: p.ink,
    secondaryColor: p.bgSunken,
    secondaryBorderColor: p.inkGhost,
    secondaryTextColor: p.ink,
    tertiaryColor: p.bg,
    tertiaryBorderColor: p.inkGhost,
    tertiaryTextColor: p.ink,
    mainBkg: p.bgRaised,
    nodeBorder: p.accentDim,
    nodeTextColor: p.ink,
    clusterBkg: p.bgSunken,
    clusterBorder: p.inkGhost,
    lineColor: p.inkDim,
    textColor: p.ink,
    titleColor: p.ink,
    edgeLabelBackground: p.bg,
    noteBkgColor: p.bgSunken,
    noteBorderColor: p.accentDim,
    noteTextColor: p.ink,
  };
}

export function mermaidConfig(dark: boolean, palette: MermaidPalette | null = null): MermaidConfig {
  const theme = palette
    ? { theme: 'base' as const, themeVariables: mermaidThemeVariables(palette, dark) }
    : { theme: dark ? ('dark' as const) : ('default' as const) };
  return {
    startOnLoad: false,
    // Diagram source comes from shared documents and is untrusted.
    securityLevel: 'strict',
    dompurifyConfig: MERMAID_LABEL_PURIFY,
    secure: MERMAID_SECURE_KEYS,
    // Throw on a parse error without drawing mermaid's error diagram, and
    // clean up the scratch element it would otherwise leave on <body>.
    suppressErrorRendering: true,
    ...theme,
    // Mermaid 12 switched the defaults to the `neo` look and the ELK layout;
    // keep the classic look and dagre layout that documents were written against.
    look: 'classic',
    layout: 'dagre',
  };
}

// CSS functions that fetch a resource. The lookbehind skips identifiers that
// merely end in a function name (`getImage()`).
const CSS_FETCH_FN = /(?<![\w-])((?:-webkit-|-moz-)?(?:url|src|image-set|image|cross-fade|element))(\s*)\((\s*['"]?#)?/gi;
export const WORD_JOINER = String.fromCodePoint(0x2060);

// `url(#arrowhead)` has one argument and points inside the SVG, so it is left
// alone. The other functions are always broken: `image-set("#a" 1x,
// "//x/p.png" 2x)` can still pick a remote image after a fragment.
const isLocalRef = (name: string, fragment: string | undefined) =>
  fragment !== undefined && name.toLowerCase() === 'url';

const breakFetches = (text: string) =>
  text.replace(CSS_FETCH_FN, (m, name: string, space: string, fragment: string | undefined) =>
    isLocalRef(name, fragment) ? m : `${name}${WORD_JOINER}${space}(${fragment ?? ''}`);

const fetches = (text: string) =>
  [...text.matchAll(CSS_FETCH_FN)].some(m => !isLocalRef(m[1], m[3]));

function codePoint(hex: string): string | null {
  const cp = parseInt(hex, 16);
  return cp > 0 && cp <= 0x10ffff ? String.fromCodePoint(cp) : null;
}

// One layer of JSON/YAML string escapes, as directives and frontmatter are
// decoded: backslash-u (4 hex digits), backslash-x (2), backslash-U (8), and
// escaped backslashes, quotes and slashes, and whitespace escapes. Escapes it
// doesn't know are kept, so a CSS escape such as `\72` survives for the next
// step (CSS escapes are checked before each config layer is decoded).
function decodeConfigEscapes(text: string): string {
  return text.replace(
    /\\(?:u([0-9a-fA-F]{4})|x([0-9a-fA-F]{2})|U([0-9a-fA-F]{8})|([\\"'/])|([nrtbfv0aeN_LP ]))/g,
    // Whitespace and control escapes (newline, tab, YAML's next-line and
    // so on) become a space: "\nurl(" is a newline, then a live `url(`.
    (m, u, x, U, ch, ws) => ch ?? (ws ? ' ' : codePoint(u ?? x ?? U) ?? m),
  );
}

const REPLACEMENT = String.fromCodePoint(0xfffd);

// CSS escapes (`u\72l(`). A CSS-escaped `(` is part of an identifier, not a
// call, so it is not decoded to `(`.
function decodeCssEscapes(text: string): string {
  return text.replace(/\\(?:([0-9a-f]{1,6})\s?|([^\n]))/gi, (_, hex: string | undefined, ch: string) => {
    const out = hex === undefined ? ch : codePoint(hex) ?? REPLACEMENT;
    return out === '(' ? REPLACEMENT : out;
  });
}

// True if CSS would see a fetch once some number of config-escape layers and
// then CSS escapes are decoded (`"u\\72l("` in JSON is `u\72l(` in CSS).
function fetchesOnceDecoded(text: string): boolean {
  // A YAML double-quoted line continuation drops the break and the next
  // line's leading spaces and tabs: "u\<newline>    rl(" is "url(".
  let t = text.replace(/\\\n[ \t]*/g, '');
  for (let layer = 0; layer < 4; layer++) {
    if (fetches(t) || fetches(decodeCssEscapes(t))) return true;
    const next = decodeConfigEscapes(t);
    if (next === t) return false;
    t = next;
  }
  // Escapes nested this deep have no use in a diagram.
  return true;
}

/** A diagram refused because it would load a remote resource. */
export class MermaidSafetyError extends Error {}

/**
 * Make a diagram's source unable to load remote resources through CSS.
 *
 * `style`, `classDef`, C4 `$bgColor` and diagram config values all end up in
 * the SVG's CSS or paint attributes, so `style A fill:url(//tracker/p.png)`
 * makes every viewer fetch the URL. Mermaid draws into a scratch element in
 * the live page to measure text, so the fetch happens during `render()` and
 * cleaning the returned SVG is too late; the source has to be fixed first.
 *
 * A word joiner (U+2060: zero width, no line break) goes between the function
 * name and `(`, so CSS no longer reads it as `url(` and drops the declaration.
 * In a label it is invisible and does not change wrapping. The whole source is
 * changed, not just style statements: CSS values also arrive through sequence
 * `rect`/`box` colors, positional C4 arguments and config, and a narrower rule
 * is easy to get around.
 *
 * Escaped forms have no use in a normal diagram, so a source that still loads
 * a URL once escapes and line continuations are decoded is rejected.
 */
export function neutralizeMermaidSource(source: string): string {
  // Mermaid normalizes line endings later; do it first so a `\` + CRLF
  // continuation is seen.
  const out = breakFetches(source.replace(/\r\n?/g, '\n'));
  if (out.includes('\\') && fetchesOnceDecoded(out)) {
    throw new MermaidSafetyError('Diagram styles load a remote URL through escaped CSS');
  }
  return out;
}

let mermaidLock: Promise<unknown> = Promise.resolve();

/**
 * Run `task` once every earlier task has settled. Mermaid's config and its
 * per-type diagram dbs are module globals shared by every DocumentView, so
 * `initialize`, `assertNoRemoteImages` and `render` from different views (an
 * old view still rendering while a new one mounts) must not interleave. Don't
 * call it from inside a task; that would wait on itself.
 */
export function withMermaidLock<T>(task: () => Promise<T>): Promise<T> {
  const run = mermaidLock.then(task, task);
  mermaidLock = run.catch(() => undefined);
  return run;
}

/**
 * Image URLs a parsed diagram loads while it renders: flowchart image nodes
 * (`A@{ img: "…" }`, drawn with `new Image()` and an SVG `<image>`) and
 * sequence actor `icon` properties (an SVG `<image>`). An icon starting with
 * `@` points at an element inside the SVG and loads nothing.
 */
export function diagramImageUrls(db: unknown): string[] {
  const d = db as { getVertices?: () => unknown; getActors?: () => unknown };
  const urls: string[] = [];
  for (const items of [d.getVertices?.(), d.getActors?.()]) {
    if (!items || typeof items !== 'object') continue;
    const values = items instanceof Map ? [...items.values()] : Object.values(items);
    for (const v of values as { img?: unknown; properties?: { icon?: unknown } }[]) {
      if (typeof v?.img === 'string' && v.img.trim()) urls.push(v.img.trim());
      const icon = v?.properties?.icon;
      if (typeof icon === 'string' && icon.trim() && !icon.trim().startsWith('@')) urls.push(icon.trim());
    }
  }
  return urls;
}

/**
 * True if loading `src` from a page at `base` would contact another site.
 * Same-origin URLs are allowed on purpose (documents can show this site's
 * assets); the server's GET endpoints have no side effects.
 */
export function isRemoteImage(src: string, base: string): boolean {
  let url: URL;
  try {
    url = new URL(src, base);
  } catch {
    return false; // The browser could not load it either.
  }
  if (url.protocol === 'data:' || url.protocol === 'blob:') return false;
  return url.origin !== new URL(base).origin;
}

/**
 * Throw if a diagram would load an image from another site. These loads are
 * plain URLs, not CSS, so `neutralizeMermaidSource` can't catch them, and
 * mermaid's `strict` level allows them. The diagram is parsed once without
 * rendering to read them. Every diagram is parsed: a text prefilter for `img`
 * could be split by YAML continuations or escapes in a quoted key.
 *
 * This parse skips the directive and frontmatter handling `render` does, so
 * the diagram type is detected with the previous render's config. The types
 * config can switch between (flowchart, flowchart-v2, flowchart-elk) share one
 * db, and a parse error here is rethrown, so a mismatch fails closed.
 */
export async function assertNoRemoteImages(mermaid: Mermaid, source: string, base: string): Promise<void> {
  // A parse error is rethrown rather than skipped, so the check can't be
  // bypassed by something only this pass fails to parse.
  const diagram = await mermaid.mermaidAPI.getDiagramFromText(source);
  const remote = diagramImageUrls(diagram.db).find(src => isRemoteImage(src, base));
  if (remote) {
    throw new MermaidSafetyError(`Diagram images must be data: URLs or on this site; not loading ${remote.slice(0, 200)}`);
  }
}

const MERMAID_ERROR_MAX = 400;

// A name `neutralizeMermaidSource` split from its `(`.
const REWRITTEN_CALL = new RegExp(`[\\w-]${WORD_JOINER}\\s*\\(`);

const REWRITE_HINT =
  'Names like url, src, image and element followed by "(" are changed so they cannot load remote resources. ' +
  'A node with one of these IDs, such as src(Source), needs another ID.';

/**
 * Text shown above a mermaid block that failed to render. Pass the source
 * that was rendered so a parse error caused by `neutralizeMermaidSource`
 * explains itself.
 */
export function mermaidErrorMessage(err: unknown, renderedSource = ''): string {
  const raw = err instanceof Error ? err.message : String(err);
  const msg = raw.trim() || 'Unknown error';
  const clipped = msg.length > MERMAID_ERROR_MAX ? `${msg.slice(0, MERMAID_ERROR_MAX)}…` : msg;
  const hint = REWRITTEN_CALL.test(renderedSource) && !(err instanceof MermaidSafetyError) ? `\n${REWRITE_HINT}` : '';
  return `Diagram could not be rendered\n${clipped}${hint}`;
}
