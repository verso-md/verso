// Until an old revision is shown with its own images (#66), it gets the current ones,
// and RevisionStrip says so. That notice and this file go together.
import { unified } from 'unified';
import remarkFrontmatter from 'remark-frontmatter';
import remarkGfm from 'remark-gfm';
import remarkParse from 'remark-parse';

export const OLD_IMAGES_NOTICE = 'Images may be newer than this revision.';

/**
 * Whether a Mermaid diagram seems to load an image: a flowchart's `A@{ img: "…" }` or a
 * sequence actor's `icon` (see `diagramImageUrls`). From its text, as parsing it takes
 * Mermaid itself. Good enough for a notice, not for a safety check.
 */
function diagramHasImages(source: string): boolean {
  return /@\{[^}]*\bimg["']?\s*:\s*["']?(?!data:)[^\s"']/i.test(source)
    || (/\bsequenceDiagram\b/.test(source) && /["']icon["']\s*:\s*["'](?!data:|@)[^\s"']/i.test(source));
}

/** Whether a Markdown document shows any image. */
export function hasImages(markdown: string): boolean {
  const visit = (node: { type: string; value?: string; lang?: string | null; children?: any[] }): boolean =>
    node.type === 'image' || node.type === 'imageReference'
    || (node.type === 'html' && /<img\b/i.test(node.value ?? ''))
    || (node.type === 'code' && node.lang === 'mermaid' && diagramHasImages(node.value ?? ''))
    || (node.children?.some(visit) ?? false);
  try {
    return visit(unified().use(remarkParse).use(remarkFrontmatter, ['yaml', 'toml']).use(remarkGfm).parse(markdown));
  } catch {
    // Nested too deeply to parse: its source is shown instead (see renderDocument.ts).
    return false;
  }
}
