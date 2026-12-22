import { Decoration, ViewPlugin, type DecorationSet, type EditorView, type ViewUpdate } from '@codemirror/view';

// Leading indentation, then any run of blockquote and list markers in any
// order (`> - `, `- > `, `- - `), then an optional task box: the text
// wrapped lines should line up after. A list marker needs whitespace after
// it, so `1.5 million` and `-not` aren't markers. Every repetition starts
// with a non-space character, so the pattern can't backtrack badly.
const PREFIX = /^[ \t]*(?:(?:>|(?:[-*+]|\d{1,9}[.)])(?=[ \t]))[ \t]*)*(?:\[[ xX]\][ \t]+)?/;

/**
 * Columns a wrapped continuation of `text` should be indented by so it lines
 * up with the line's content: `- item` hangs at 2, `  1. item` at 5,
 * `> quote` at 2. 0 when the line has no prefix or nothing after it.
 */
export function hangingIndentColumns(text: string, tabSize = 4): number {
  const prefix = PREFIX.exec(text)?.[0] ?? '';
  if (prefix.length === text.length) return 0;
  let col = 0;
  for (const ch of prefix) col = ch === '\t' ? col + tabSize - (col % tabSize) : col + 1;
  return col;
}

const lineDecos = new Map<number, Decoration>();

function lineDeco(cols: number): Decoration {
  let deco = lineDecos.get(cols);
  if (!deco) {
    // The editor font is monospace, so `ch` is one column. The first line
    // is pulled back by the same amount, so only wrapped lines move.
    deco = Decoration.line({ attributes: { style: `padding-left: ${cols}ch; text-indent: -${cols}ch` } });
    lineDecos.set(cols, deco);
  }
  return deco;
}

function build(view: EditorView): DecorationSet {
  const decos = [];
  const { doc, tabSize } = view.state;
  for (const { from, to } of view.visibleRanges) {
    for (let pos = from; pos <= to; ) {
      const line = doc.lineAt(pos);
      const cols = hangingIndentColumns(line.text, tabSize);
      if (cols > 0) decos.push(lineDeco(cols).range(line.from));
      pos = line.to + 1;
    }
  }
  return Decoration.set(decos);
}

/** Wrapped lines of list items, quotes and indented text keep their indent. */
export const hangingIndent = ViewPlugin.fromClass(
  class {
    decorations: DecorationSet;
    constructor(view: EditorView) {
      this.decorations = build(view);
    }
    update(update: ViewUpdate) {
      if (update.docChanged || update.viewportChanged || update.startState.tabSize !== update.state.tabSize) this.decorations = build(update.view);
    }
  },
  { decorations: v => v.decorations },
);
