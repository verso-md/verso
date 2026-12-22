import { HighlightStyle, defaultHighlightStyle } from '@codemirror/language';
import { tags, type Tag } from '@lezer/highlight';

// Colors for the source editor, from the palette in app.css, so they follow
// the light/dark scheme. CodeMirror's default style hard-codes light-mode
// hex colors (URLs and fence info strings in CodeMirror's `#219` blue measure
// about 1.4:1 on the dark background).
//
// Contrast, on --bg and on --bg-raised (the active line), light / dark:
//   --accent-on-tint  5.62 / 5.14   6.77 / 6.06
//   --ink-dim         5.59 / 5.11   5.97 / 5.34
//   --ink-faint       4.95 / 4.53   5.12 / 4.58
// Plain --accent is only 4.24:1 on --bg-raised in light mode, hence
// --accent-on-tint for links. editorHighlight.test.ts checks these against
// app.css. tags.invalid, which the default paints red, is left in --ink.
const LINK = 'var(--accent-on-tint)';
const MUTED = 'var(--ink-faint)';
const DIM = 'var(--ink-dim)';

// Every tag the default style colors gets a palette color here, so none of
// its hex colors survive. Markdown itself uses url, labelName (fence info,
// link labels), meta (markup marks), contentSeparator, comment, string
// (link titles), escape and character; the rest can show up in inline HTML.
const colors: [Tag | Tag[], string][] = [
  [[tags.url, tags.labelName], LINK],
  [[tags.meta, tags.contentSeparator, tags.comment], MUTED],
  [[tags.string, tags.deleted, tags.regexp, tags.escape, tags.special(tags.string), tags.character], DIM],
  [[tags.keyword, tags.atom, tags.bool, tags.literal, tags.inserted, tags.typeName, tags.namespace, tags.className, tags.macroName, tags.special(tags.variableName)], DIM],
  [[tags.definition(tags.variableName), tags.local(tags.variableName), tags.definition(tags.propertyName)], 'var(--ink)'],
];

export const editorHighlightStyle = HighlightStyle.define([
  // The default's text styling, minus its colors. Its heading underline
  // reads as a link, so headings are set by weight alone.
  ...defaultHighlightStyle.specs
    .filter(spec => !spec.color)
    .map(spec => spec.tag === tags.heading ? { tag: tags.heading, fontWeight: 'bold' } : spec),
  ...colors.map(([tag, color]) => ({ tag, color })),
]);
