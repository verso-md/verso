import { describe, expect, it } from 'vitest';
import appCss from '../app.css?raw';
import { highlightTree, tags } from '@lezer/highlight';
import { markdownLanguage } from '@codemirror/lang-markdown';
import { editorHighlightStyle } from './editorHighlight';

/** Each highlighted span's text and the CSS its class carries. */
function styled(source: string): { text: string; css: string }[] {
  const tree = markdownLanguage.parser.parse(source);
  const rules = editorHighlightStyle.module?.getRules() ?? '';
  const out: { text: string; css: string }[] = [];
  highlightTree(tree, editorHighlightStyle, (from, to, classes) => {
    const css = classes.split(' ').map(c => rules.match(new RegExp(`\\.${c}\\s*\\{([^}]*)\\}`))?.[1] ?? '').join(';');
    out.push({ text: source.slice(from, to), css });
  });
  return out;
}


/**
 * The custom properties in the first block after `marker` (the light :root or
 * the dark one). The @media print palette isn't read: the editor isn't printed.
 */
function tokens(marker: string): Record<string, string> {
  const start = appCss.indexOf(marker);
  const body = appCss.slice(appCss.indexOf('{', appCss.indexOf(':root', start)) + 1);
  const block = body.slice(0, body.indexOf('}'));
  const out: Record<string, string> = {};
  for (const m of block.replace(/\/\*[\s\S]*?\*\//g, '').matchAll(/(--[a-z-]+):\s*([^;]+);/g)) out[m[1]] = m[2].trim();
  return out;
}

type Rgb = [number, number, number];
const hex = (h: string): Rgb => [1, 3, 5].map(i => parseInt(h.slice(i, i + 2), 16)) as Rgb;

/** A palette value as sRGB: a hex color, a var(), or a color-mix of those. */
function resolve(value: string, vars: Record<string, string>): Rgb {
  const v = value.trim();
  if (v.startsWith('#')) return hex(v);
  const ref = v.match(/^var\((--[a-z-]+)\)$/);
  if (ref) return resolve(vars[ref[1]], vars);
  const mix = v.match(/^color-mix\(in srgb, (var\(--[a-z-]+\)) (\d+)%, (var\(--[a-z-]+\))\)$/);
  if (mix) {
    const p = Number(mix[2]) / 100;
    const a = resolve(mix[1], vars), b = resolve(mix[3], vars);
    return a.map((x, i) => x * p + b[i] * (1 - p)) as Rgb;
  }
  throw new Error(`unhandled palette value: ${v}`);
}

function contrast(a: Rgb, b: Rgb): number {
  const lum = (c: Rgb) => {
    const [r, g, bl] = c.map(x => { const s = x / 255; return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4; });
    return 0.2126 * r + 0.7152 * g + 0.0722 * bl;
  };
  const [hi, lo] = [lum(a), lum(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
}

describe('editorHighlightStyle', () => {
  it('keeps every color at 4.5:1 or more on the editor and active-line backgrounds', () => {
    const rules = editorHighlightStyle.module?.getRules() ?? '';
    const used = new Set([...rules.matchAll(/color:\s*(var\(--[a-z-]+\))/g)].map(m => m[1]));
    const light = tokens(':root');
    const schemes = { light, dark: { ...light, ...tokens('prefers-color-scheme: dark') } };
    for (const [scheme, vars] of Object.entries(schemes)) {
      for (const color of used) {
        for (const bg of ['--bg', '--bg-raised']) {
          const ratio = contrast(resolve(color, vars), resolve(vars[bg], vars));
          expect(ratio, `${color} on ${bg} (${scheme})`).toBeGreaterThanOrEqual(4.5);
        }
      }
    }
  });

  it('uses only palette variables for color', () => {
    const rules = editorHighlightStyle.module?.getRules() ?? '';
    const colors = [...rules.matchAll(/color:\s*([^;}]+)/g)].map(m => m[1].trim());
    expect(colors.length).toBeGreaterThan(0);
    for (const c of colors) expect(c).toMatch(/^var\(--[a-z-]+\)$/);
  });

  it('colors URLs and fence info as links, markup as muted ink', () => {
    const spans = styled('# Title\n\n[link](https://example.com)\n\n```rust\nfn main() {}\n```\n');
    const css = (text: string) => spans.find(s => s.text === text)?.css ?? '';
    expect(css('https://example.com')).toContain('var(--accent-on-tint)');
    expect(css('rust')).toContain('var(--accent-on-tint)');
    expect(css('#')).toContain('var(--ink-faint)');
    expect(css('```')).toContain('var(--ink-faint)');
  });

  it('sets headings in bold without an underline', () => {
    const rule = editorHighlightStyle.specs.find(s => s.tag === tags.heading);
    expect(rule).toEqual({ tag: tags.heading, fontWeight: 'bold' });
  });
});
