import { findTextBySourcePosition, findTextInDom, plainTextWithDefinitions, type SourceElementBounds, type TextIndex } from './anchor';
import { findInSourceFallback } from './renderDocument';
import { spanInFile } from './suggestionPreview';
import { sourceOffset } from './taskList';
import type { Anchor, AnchorState } from './types';

/**
 * Where an anchor's text is in `article`, the rendered `content`: by source position,
 * then by prefix and suffix. The anchor's offsets may be for the committed text, which
 * differs from the file in line endings and such, so they are mapped to the file first.
 *
 * One that isn't attached (`state`) has the offsets it had before (spec §14.9), so they
 * only count if its text is still right there, and not if it is somewhere near.
 */
export function locateInDocument(
  article: Element,
  content: string,
  anchor: Anchor,
  state: AnchorState | undefined,
  definitions: string,
  sourceIndex?: SourceElementBounds[],
  index?: TextIndex,
): Range | null {
  const { exact, start, end, holds } = spanInFile(content, anchor, plainTextWithDefinitions(definitions));
  // Rendered elements have the offsets the Markdown parser reported.
  const skipped = sourceOffset(content, 0);
  // Offsets past the end of the file hold nothing, and say nothing about where the text is.
  const isKnown = start < end && (holds || (state ?? 'attached') === 'attached');
  const byPosition = !isKnown ? null : article.querySelector('pre.source-fallback')
    ? findInSourceFallback(article, content, holds ? content.slice(start, end) : exact, start, end)
    : findTextBySourcePosition(article, exact, start - skipped, end - skipped, sourceIndex, definitions, content.slice(skipped));
  return byPosition
    ?? findTextInDom(article, exact, anchor.prefix || undefined, anchor.suffix || undefined, index, definitions);
}
