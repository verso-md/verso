// The canonical form of a document's text, which is what revisions hold and what
// accepting a suggestion works on. Must match `crates/verso-core/src/canon.rs`.

const WHITE_SPACE = /\p{White_Space}/u;

/** `line` without whitespace at its end, as Rust's `trim_end` (`trimEnd` also drops U+FEFF). */
function trimEnd(line: string): string {
  let end = line.length;
  while (end > 0 && WHITE_SPACE.test(line[end - 1])) end--;
  return line.slice(0, end);
}

/** `content` in canonical form (spec §3). */
export function canonicalize(content: string): string {
  const lines = content.replace(/^\uFEFF+/, '').replace(/\r\n?/g, '\n').split('\n')
    // Two spaces at the end of a line are a hard line break.
    .map(line => (line.endsWith('  ') ? `${trimEnd(line)}  ` : trimEnd(line)));
  while (lines.length > 1 && lines[lines.length - 1] === '') lines.pop();
  return `${lines.join('\n')}\n`.replace(/\n{4,}/g, '\n\n\n').normalize('NFC');
}

/**
 * Where [start, end) of `content` is in `canonical`, its canonical form. Null if it
 * begins or ends within what canonicalization changes, such as a decomposed `é`.
 */
export function canonicalSpan(
  content: string,
  canonical: string,
  { start, end }: { start: number; end: number },
): { start: number; end: number } | null {
  if (content === canonical) return { start, end };
  // The end of a text is canonicalized differently, so don't let it be the end.
  const upTo = (at: number) => canonicalize(`${content.slice(0, at)}x`).slice(0, -2);
  const before = upTo(start);
  const through = upTo(end);
  if (!canonical.startsWith(through) || !through.startsWith(before) || before === through) return null;
  return { start: before.length, end: through.length };
}
