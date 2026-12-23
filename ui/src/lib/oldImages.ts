// Where an old revision gets the current images instead of its own, RevisionStrip says so.
import { unified } from 'unified';
import remarkFrontmatter from 'remark-frontmatter';
import remarkGfm from 'remark-gfm';
import remarkParse from 'remark-parse';

/** For a server that can't send a revision's own images (see `imageRevision`). */
export const OLD_IMAGES_NOTICE = 'Images may be newer than this revision.';
/** For every server: a revision doesn't record the files that its diagrams load. */
export const OLD_DIAGRAM_IMAGES_NOTICE = 'Images in diagrams may be newer than this revision.';

/**
 * Whether a Mermaid diagram seems to load an image: a flowchart's `A@{ img: "…" }` or a
 * sequence actor's `icon` (see `diagramImageUrls`). From its text, as parsing it takes
 * Mermaid itself. Good enough for a notice, not for a safety check.
 */
function diagramHasImages(source: string): boolean {
  return /@\{[^}]*\bimg["']?\s*:\s*["']?(?!data:)[^\s"']/i.test(source)
    || (/\bsequenceDiagram\b/.test(source) && /["']icon["']\s*:\s*["'](?!data:|@)[^\s"']/i.test(source));
}

/** Whether a Markdown document shows any image, or any `inDiagrams` only. */
export function hasImages(markdown: string, where: 'anywhere' | 'inDiagrams' = 'anywhere'): boolean {
  const visit = (node: { type: string; value?: string; lang?: string | null; children?: any[] }): boolean =>
    (where === 'anywhere' && (node.type === 'image' || node.type === 'imageReference'
      || (node.type === 'html' && /<img\b/i.test(node.value ?? ''))))
    || (node.type === 'code' && node.lang === 'mermaid' && diagramHasImages(node.value ?? ''))
    || (node.children?.some(visit) ?? false);
  try {
    return visit(unified().use(remarkParse).use(remarkFrontmatter, ['yaml', 'toml']).use(remarkGfm).parse(markdown));
  } catch {
    // Nested too deeply to parse: its source is shown instead (see renderDocument.ts).
    return false;
  }
}
