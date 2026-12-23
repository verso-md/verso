// Until an old revision is shown with its own images (#66), it gets the current ones,
// and RevisionStrip says so. That notice and this file go together.
import { unified } from 'unified';
import remarkFrontmatter from 'remark-frontmatter';
import remarkGfm from 'remark-gfm';
import remarkParse from 'remark-parse';

export const OLD_IMAGES_NOTICE = 'Images may be newer than this revision.';

/** Whether a Markdown document shows any image. */
export function hasImages(markdown: string): boolean {
  const visit = (node: { type: string; value?: string; children?: any[] }): boolean =>
    node.type === 'image' || node.type === 'imageReference'
    || (node.type === 'html' && /<img\b/i.test(node.value ?? ''))
    || (node.children?.some(visit) ?? false);
  try {
    return visit(unified().use(remarkParse).use(remarkFrontmatter, ['yaml', 'toml']).use(remarkGfm).parse(markdown));
  } catch {
    // Nested too deeply to parse: its source is shown instead (see renderDocument.ts).
    return false;
  }
}
