import { describe, expect, it, vi } from 'vitest';
import DOMPurify from 'dompurify';
import {
  MERMAID_LABEL_PURIFY,
  MERMAID_SECURE_KEYS,
  MermaidSafetyError,
  WORD_JOINER,
  assertNoRemoteImages,
  isRemoteImage,
  mermaidConfig,
  mermaidErrorMessage,
  readMermaidPalette,
  neutralizeMermaidSource,
  withMermaidLock,
} from './mermaidConfig';

// Mermaid's ESM build inlines its own DOMPurify copy (same version today, plus
// mermaid's `<a target>` hooks). This runs the allowlist through the npm package
// as a proxy for that instance, not through mermaid itself.
const purify = (html: string) => DOMPurify.sanitize(html, MERMAID_LABEL_PURIFY).toString();

describe('MERMAID_LABEL_PURIFY', () => {
  it('drops images, links and scripts but keeps their text', () => {
    expect(purify(`<img src="https://example.com/t.png" onerror="alert(1)">x`)).toBe('x');
    expect(purify(`<a href="https://example.com">link</a>`)).toBe('link');
    expect(purify(`<script>alert(1)</script>ok`)).toBe('ok');
    expect(purify(`<style>*{background:url(https://example.com)}</style>ok`)).toBe('ok');
  });

  it('strips resource, link and style attributes from allowed tags', () => {
    expect(purify(`<span style="background:url(https://example.com)" class="c" onclick="x()">t</span>`))
      .toBe('<span>t</span>');
    expect(purify(`<math href="https://example.com"><mi>x</mi></math>`)).toBe('<math><mi>x</mi></math>');
  });

  it('keeps line breaks, inline formatting and MathML', () => {
    expect(purify('a<br>b')).toBe('a<br>b');
    expect(purify('<strong>s</strong> <em>e</em> H<sub>2</sub>O')).toBe('<strong>s</strong> <em>e</em> H<sub>2</sub>O');
    expect(purify('<math display="block"><msup><mi>x</mi><mn>2</mn></msup></math>'))
      .toBe('<math display="block"><msup><mi>x</mi><mn>2</mn></msup></math>');
    // \boxed and \cancel use menclose; without `notation` it falls back to longdiv.
    expect(purify('<math><menclose notation="box"><mi>x</mi></menclose></math>'))
      .toBe('<math><menclose notation="box"><mi>x</mi></menclose></math>');
    expect(purify('<math><menclose notation="updiagonalstrike"><mi>y</mi></menclose></math>'))
      .toBe('<math><menclose notation="updiagonalstrike"><mi>y</mi></menclose></math>');
  });
});

describe('mermaidConfig', () => {
  it('keeps strict security and the pre-12 look', () => {
    const cfg = mermaidConfig(false);
    expect(cfg.securityLevel).toBe('strict');
    expect(cfg.dompurifyConfig).toBe(MERMAID_LABEL_PURIFY);
    expect(cfg.secure).toBe(MERMAID_SECURE_KEYS);
    expect(cfg).toMatchObject({ theme: 'default', look: 'classic', layout: 'dagre' });
    expect(mermaidConfig(true).theme).toBe('dark');
  });

  const palette = {
    bg: '#f6f4f0', bgRaised: '#edeae4', bgSunken: '#e8e5de', ink: '#1d1b18',
    inkDim: '#65615d', inkGhost: '#c0bcb6', accentDim: '#a68b5b',
  };

  it('themes diagrams from the palette when one is given', () => {
    const cfg = mermaidConfig(true, palette);
    expect(cfg.theme).toBe('base');
    expect(cfg.themeVariables).toMatchObject({
      darkMode: true,
      background: '#f6f4f0',
      primaryColor: '#edeae4',
      primaryBorderColor: '#a68b5b',
      primaryTextColor: '#1d1b18',
      lineColor: '#65615d',
    });
    expect(cfg.securityLevel).toBe('strict');
  });

  it('reads hex palette tokens and gives up on anything else', () => {
    const vars: Record<string, string> = {
      '--bg': ' #f6f4f0', '--bg-raised': '#edeae4', '--bg-sunken': '#e8e5de', '--ink': '#1d1b18',
      '--ink-dim': '#65615d', '--ink-ghost': '#c0bcb6', '--accent-dim': '#a68b5b',
    };
    const style = (v: Record<string, string>) => ({ getPropertyValue: (k: string) => v[k] ?? '' });
    expect(readMermaidPalette(style(vars))).toEqual(palette);
    expect(readMermaidPalette(style({ ...vars, '--accent-dim': '' }))).toBeNull();
    expect(readMermaidPalette(style({ ...vars, '--ink': 'url(//x/p.png)' }))).toBeNull();
  });
});

describe('mermaidErrorMessage', () => {
  it('prefixes the error and clips long messages', () => {
    expect(mermaidErrorMessage(new Error('Parse error on line 3'))).toBe('Diagram could not be rendered\nParse error on line 3');
    expect(mermaidErrorMessage('')).toBe('Diagram could not be rendered\nUnknown error');
    const long = mermaidErrorMessage(new Error('x'.repeat(1000)));
    expect(long.endsWith('…')).toBe(true);
    expect(long.length).toBeLessThan(450);
  });

  it('explains a parse error caused by the url( rewrite', () => {
    const src = neutralizeMermaidSource('flowchart LR\n  src(Source) --> B');
    expect(mermaidErrorMessage(new Error('Lexical error'), src)).toMatch(/src\(Source\), needs another ID/);
    expect(mermaidErrorMessage(new Error('Lexical error'), 'flowchart LR\n  A --> B')).not.toMatch(/another ID/);
    // A word joiner the author typed, and the app's own refusals, get no hint.
    expect(mermaidErrorMessage(new Error('x'), `flowchart LR\n  A[a${WORD_JOINER} b]`)).not.toMatch(/another ID/);
    expect(mermaidErrorMessage(new MermaidSafetyError('Diagram images must be…'), src)).not.toMatch(/another ID/);
  });
});

describe('mermaid.initialize with mermaidConfig', () => {
  it('adds dompurifyConfig to the secure keys without dropping the defaults', async () => {
    const mermaid = (await import('mermaid')).default;
    mermaid.initialize(mermaidConfig(false));
    const secure = mermaid.mermaidAPI.getSiteConfig().secure;
    expect(secure).toContain('dompurifyConfig');
    expect(secure).toContain('securityLevel');
  });
});

describe('directive keys locked by mermaidConfig', () => {
  const tracker = 'url(//tracker.example/p.png)';
  const directives: Record<string, unknown> = {
    themeCSS: `.node rect { background: ${tracker} }`,
    fontFamily: `x; background: ${tracker}`,
    altFontFamily: `x; background: ${tracker}`,
    themeVariables: { primaryColor: tracker, fontFamily: tracker },
    theme: 'forest',
    dompurifyConfig: { ALLOWED_TAGS: ['img'] },
    sequence: { actorFontFamily: tracker, noteFontFamily: tracker, messageFontFamily: tracker },
    gantt: { taskFontFamily: tracker },
    c4: { personFontFamily: tracker, boundaryFontFamily: tracker },
  };

  it.each(Object.entries(directives))('ignores %s from an init directive', async (key, value) => {
    const mermaid = (await import('mermaid')).default;
    mermaid.initialize(mermaidConfig(false));
    const before = JSON.stringify(mermaid.mermaidAPI.getConfig());
    await mermaid.parse(`%%{init: ${JSON.stringify({ [key]: value })}}%%\nflowchart LR\n  A --> B`);
    const cfg = mermaid.mermaidAPI.getConfig();
    expect(JSON.stringify(cfg)).not.toContain('tracker.example');
    expect(cfg.theme).toBe('default');
    expect(cfg.dompurifyConfig).toEqual(MERMAID_LABEL_PURIFY);
    expect(JSON.stringify(cfg)).toBe(before);
  });

  it('ignores the same keys from frontmatter', async () => {
    const mermaid = (await import('mermaid')).default;
    mermaid.initialize(mermaidConfig(true));
    await mermaid.parse(`---\nconfig:\n  theme: forest\n  themeCSS: ".a { background: ${tracker} }"\n---\nflowchart LR\n  A --> B`);
    const cfg = mermaid.mermaidAPI.getConfig();
    expect(cfg.theme).toBe('dark');
    expect(cfg.themeCSS).toBeUndefined();
  });

  it('locks keys mermaid actually has (catches renames on upgrade)', async () => {
    const mermaid = (await import('mermaid')).default;
    const defaultConfig = mermaid.mermaidAPI.defaultConfig;
    const keys = new Set<string>();
    const walk = (o: object) => Object.entries(o).forEach(([k, v]) => { keys.add(k); if (v && typeof v === 'object') walk(v); });
    walk(defaultConfig);
    expect(MERMAID_SECURE_KEYS.filter(k => !keys.has(k))).toEqual(['dompurifyConfig', 'altFontFamily']); // no default value, read by mermaid's CSS code
  });
});

describe('neutralizeMermaidSource', () => {

  it('breaks CSS fetch functions in style, classDef and config values', () => {
    const src = [
      'stateDiagram-v2',
      '  classDef evil fill:url(//x/1.png),stroke:#333',
      '  style Moving fill:URL( "//x/2.png" )',
      '  style B background:image-set("//x/3.png" 1x),fill:-webkit-image-set("//x/4.png" 1x)',
      '  style C fill:cross-fade(url(//x/5), url(//x/6)),fill:src("//x/7"),fill:-moz-element(sel)',
    ].join('\n');
    const out = neutralizeMermaidSource(src);
    expect(out).not.toMatch(/(url|src|image-set|cross-fade|element)\s*\(/i);
    expect(out.replaceAll(WORD_JOINER, '')).toBe(src);
  });

  it('leaves fragment references and normal diagrams alone', () => {
    const src = 'flowchart LR\n  A[Start] --> B{OK?}\n  style A fill:#bfb,stroke:#393,marker-end:url(#arrow)\n  classDef x fill:url( "#grad" )';
    expect(neutralizeMermaidSource(src)).toBe(src);
  });

  it('breaks fetch functions wherever they appear', () => {
    for (const src of [
      '%%{init: {"journey": {"sectionFills": [\n  "url(//x/1.png)"\n]}}}%%\njourney\n  title Day',
      '---\nconfig:\n  journey:\n    sectionFills:\n      - |\n        a\n        ---\n      - url(//x/2.png)\n---\njourney',
      'sequenceDiagram\n  rect url(//x/3.png)\n  A->>B: hi\n  end\n  box url(//x/4.png) G\n  end',
      'C4Context\n  Person(a, "User")\n  UpdateElementStyle(a, "url(//x/5.png)")',
    ]) {
      const out = neutralizeMermaidSource(src);
      expect(out, src).not.toMatch(/url\(/);
      expect(out.replaceAll(WORD_JOINER, '')).toBe(src);
    }
  });

  it('breaks image functions even when an argument is a fragment', () => {
    const src = 'flowchart LR\n  A --> B\n  style A background:image-set("#a" 1x, "//x/p.png" 2x)\n  style B fill:-webkit-image-set( "#a" 1x),fill:cross-fade(#a, url(//x/q.png)),fill:-moz-element(#b)';
    const out = neutralizeMermaidSource(src);
    for (const fn of ['image-set(', '-webkit-image-set(', 'cross-fade(', '-moz-element(']) expect(out, fn).not.toContain(fn);
    expect(out.replaceAll(WORD_JOINER, '')).toBe(src);
  });

  it('keeps labels readable and leaves method names and escaped parens alone', async () => {
    const labels = 'flowchart LR\n  A[Upload image(s)] --> B["fetch url(x)"]';
    expect(neutralizeMermaidSource(labels).replaceAll(WORD_JOINER, '')).toBe(labels);

    const methods = 'classDiagram\n  class Photo {\n    +getImage() Image\n    +getElement(i) El\n    +toUrl(x) String\n  }';
    const escaped = 'flowchart LR\n  A["image\\(s\\)"] --> B["C:\\src\\dir"]';
    const mermaid = (await import('mermaid')).default;
    mermaid.initialize(mermaidConfig(false));
    for (const src of [methods, escaped]) {
      expect(neutralizeMermaidSource(src)).toBe(src);
      await expect(mermaid.parse(neutralizeMermaidSource(src))).resolves.toBeTruthy();
    }
  });

  it.each([
    ['CSS hex escape', 'style A fill:u\\72l(//x/p.png)'],
    ['CSS hex escape with space', 'style A fill:\\75 rl(//x/p.png)'],
    ['CSS char escape', 'style A fill:u\\rl(//x/p.png)'],
    ['JSON escape in a directive', '%%{init: {"journey": {"sectionFills": ["url\\u0028//x/p.png)"]}}}%%'],
    ['YAML escape in frontmatter', 'journey:\n  sectionFills: ["url\\x28//x/p.png)"]'],
    ['JSON escape around a CSS escape', '%%{init: {"journey": {"sectionFills": ["u\\\\72l(//x/p.png)"]}}}%%\njourney'],
    ['YAML escape around a CSS escape', '---\nconfig:\n  journey:\n    sectionFills: ["u\\\\72l(//x/p.png)"]\n---\njourney'],
    ['YAML hex escape spelling a CSS escape', '---\nconfig:\n  journey:\n    sectionFills: ["u\\x5c72l(//x/p.png)"]\n---\njourney'],
    ['escaped quote before a CSS escape', '%%{init: {"journey": {"sectionFills": ["\\"u\\\\72l(//x/p.png)"]}}}%%\njourney'],
    ['indented YAML line continuation', '---\nconfig:\n  journey:\n    sectionFills: ["u\\\n    rl(//x/p.png)"]\n---\njourney'],
    ['tab-indented YAML line continuation', '---\nconfig:\n  journey:\n    sectionFills: ["url\\\n\t\t(//x/p.png)"]\n---\njourney'],
    ['JSON newline escape', '%%{init: {"journey": {"sectionFills": ["\\nurl(//x/p.png)"]}}}%%\njourney'],
    ['JSON tab escape', '%%{init: {"journey": {"sectionFills": ["\\turl(//x/p.png)"]}}}%%\njourney'],
    ['YAML carriage-return escape', '---\nconfig:\n  journey:\n    sectionFills: ["\\rurl(//x/p.png)"]\n---\njourney'],
    ['YAML next-line escape', '---\nconfig:\n  journey:\n    sectionFills: ["\\Nurl(//x/p.png)"]\n---\njourney'],
    ['YAML 8-digit escape', '---\njourney:\n  sectionFills: ["url\\U00000028//x/p.png)"]\n---'],
    ['line continuation', 'style A fill:url\\\n(//x/p.png)'],
    ['CRLF line continuation', '---\r\njourney:\r\n  sectionFills: ["url\\\r\n(//x/p.png)"]\r\n---'],
  ])('rejects a URL hidden by %s', (_, src) => {
    expect(() => neutralizeMermaidSource(src)).toThrow(/remote URL/);
  });
});

describe('isRemoteImage', () => {
  const base = 'https://vso.pub/d/abc';
  it('flags other sites and allows this site, data: and blob:', () => {
    for (const src of ['https://tracker.example/p.png', '//tracker.example/p.png', 'http://vso.pub/x.png', 'HTTPS://tracker.example'])
      expect(isRemoteImage(src, base), src).toBe(true);
    for (const src of ['data:image/png;base64,AAAA', 'blob:https://vso.pub/1', '/assets/x.png', 'x.png', 'https://vso.pub/a.png'])
      expect(isRemoteImage(src, base), src).toBe(false);
  });
});

describe('assertNoRemoteImages', () => {
  const base = 'https://vso.pub/d/abc';
  const load = async () => {
    const mermaid = (await import('mermaid')).default;
    mermaid.initialize(mermaidConfig(false));
    return mermaid;
  };

  it.each([
    ['flowchart image node', 'flowchart LR\n  A@{ img: "https://tracker.example/p.png", label: "x", pos: "t", h: 60 }'],
    ['flowchart image node, YAML-escaped key', 'flowchart LR\n  A@{ "\\x69mg": "//tracker.example/p.png" }'],
    ['sequence actor icon', 'sequenceDiagram\n  participant A\n  properties A: {"icon": "https://tracker.example/i.png"}\n  A->>A: hi'],
    ['protocol-relative actor icon', 'sequenceDiagram\n  participant A\n  properties A: {"icon": "//tracker.example/i.png"}\n  A->>A: hi'],
    ['image node with an init directive', '%%{init: {"flowchart": {"defaultRenderer": "elk"}}}%%\nflowchart LR\n  A@{ img: "https://tracker.example/p.png" }'],
    ['image node with frontmatter config', '---\nconfig:\n  layout: elk\n---\ngraph TD\n  A@{ img: "https://tracker.example/p.png" }'],
  ])('rejects a %s', async (_, src) => {
    const mermaid = await load();
    await expect(assertNoRemoteImages(mermaid, src, base)).rejects.toThrow(/tracker\.example/);
  });

  it.each([
    ['data: image node', 'flowchart LR\n  A@{ img: "data:image/png;base64,AAAA", label: "x" }'],
    ['same-site image node', 'flowchart LR\n  A@{ img: "/assets/p.png", label: "x" }'],
    ['embedded actor icon', 'sequenceDiagram\n  participant A\n  properties A: {"icon": "@sprite"}\n  A->>A: hi'],
    ['label mentioning icons', 'flowchart LR\n  A[Pick an icon] --> B[Save img]'],
    ['diagram without images', 'stateDiagram-v2\n  [*] --> Icon'],
  ])('allows a %s', async (_, src) => {
    const mermaid = await load();
    await expect(assertNoRemoteImages(mermaid, src, base)).resolves.toBeUndefined();
  });

  // Mermaid 12.3 turns the newline inside `@{…}` into `<br/>` before YAML
  // sees it, so a continued key is a YAML error today. Either way the diagram
  // must not get past the check.
  it('does not let a continued quoted key through', async () => {
    const mermaid = await load();
    const src = 'flowchart LR\n  A@{ "i\\\n  mg": "https://tracker.example/p.png", label: "x" }';
    await expect(assertNoRemoteImages(mermaid, src, base)).rejects.toThrow();
  });

  it('throws MermaidSafetyError and parses every diagram, not only ones that mention img', async () => {
    const mermaid = await load();
    await expect(assertNoRemoteImages(mermaid, 'flowchart LR\n  A@{ img: "//t.example/p" }', base))
      .rejects.toBeInstanceOf(MermaidSafetyError);
    // mermaidAPI is frozen, so use a stand-in to see whether it parses.
    const getDiagramFromText = vi.fn(mermaid.mermaidAPI.getDiagramFromText);
    const fake = { mermaidAPI: { getDiagramFromText } } as unknown as typeof mermaid;
    await assertNoRemoteImages(fake, 'flowchart LR\n  A --> B', base);
    expect(getDiagramFromText).toHaveBeenCalledTimes(1);
  });

  // assertNoRemoteImages knows two places mermaid loads a URL from the
  // source. A new one in an upgrade should fail here, not ship unchecked.
  it('mermaid has no image-loading code paths beyond the two that are checked', () => {
    const chunks = import.meta.glob<string>('/node_modules/mermaid/dist/chunks/mermaid.core/*.mjs', {
      query: '?raw', import: 'default', eager: true,
    });
    expect(Object.keys(chunks).length).toBeGreaterThan(10);
    let count = 0;
    for (const text of Object.values(chunks)) {
      count += text.match(/new Image\(\)|append\("(?:svg:)?image"\)|\.src = /g)?.length ?? 0;
    }
    // imageSquare: `new Image()` + `img.src =` + `append("image")`; drawImage: `append("image")`.
    expect(count).toBe(4);
  });
});

describe('withMermaidLock', () => {
  it('runs tasks one at a time, in order, and keeps going after a failure', async () => {
    const log: string[] = [];
    let release!: () => void;
    const first = withMermaidLock(async () => {
      log.push('a start');
      await new Promise<void>(r => (release = r));
      log.push('a end');
    });
    const second = withMermaidLock(async () => {
      log.push('b');
      throw new Error('boom');
    });
    const third = withMermaidLock(async () => log.push('c'));
    await Promise.resolve();
    await Promise.resolve();
    expect(log).toEqual(['a start']);
    release();
    await first;
    await expect(second).rejects.toThrow('boom');
    await third;
    expect(log).toEqual(['a start', 'a end', 'b', 'c']);
  });
});
