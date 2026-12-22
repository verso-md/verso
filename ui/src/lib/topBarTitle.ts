/**
 * What the top bar shows next to the mark: the document title, the filename,
 * both, or neither.
 */
export interface TopBarTitleInput {
  title: string;
  filename: string;
  /** Served by a hosted server (vso.pub or another). */
  hosted: boolean;
  /** The hosted document ID from `__VERSO_API__`, or null locally. */
  hostedDocId: string | null;
  /** The rendered first H1 is on screen in reading mode. */
  titleHeadingInView: boolean;
  /** Reading mode is showing (not the editor or a diff). */
  reading: boolean;
}

export function topBarTitleParts(i: TopBarTitleInput): { showTitle: boolean; showFilename: boolean } {
  // The hosted server falls back to the document ID as the title when there is no
  // `# ` heading. That's no more useful than the ID as a filename.
  const titleIsId = i.hostedDocId !== null && i.title === i.hostedDocId;
  // In reading mode the H1 carries the title while it's on screen; the editor
  // and diff view have no rendered H1, so the bar always shows it there.
  const showTitle = !titleIsId && (!i.reading || !i.titleHeadingInView);
  // Hosted, the filename is the document ID. Locally it can tell apart the
  // documents in one workspace. Without a heading the title falls back to the
  // filename; when that title is showing, show the name once. Only dedupe
  // then: an H1 that happens to match the filename doesn't hide it.
  const showFilename = !i.hosted && !(showTitle && i.title === i.filename);
  return { showTitle, showFilename };
}

/**
 * Narrower than this, a truncated title is a couple of letters and an
 * ellipsis (about 31px at 320px wide), which says nothing.
 */
export const MIN_TITLE_WIDTH = 56;

/**
 * Whether the title is cut to a sliver: shown narrower than MIN_TITLE_WIDTH
 * and narrower than its text. A short title that fits is never squeezed.
 */
export function titleSqueezed(shownWidth: number, fullWidth: number, min = MIN_TITLE_WIDTH): boolean {
  return shownWidth < fullWidth && shownWidth < min;
}

/**
 * Svelte action: marks the title `squeezed` while the controls leave it only a
 * sliver, for CSS to hide. Hidden with visibility, so it keeps its box: the
 * width it is measured by doesn't change when it hides, and nothing moves.
 * Pass the title so a new one is measured even if the box keeps its size.
 */
export function hideWhenSqueezed(node: HTMLElement, _title?: string) {
  const check = () => node.classList.toggle('squeezed', titleSqueezed(node.clientWidth, node.scrollWidth));
  const observer = new ResizeObserver(check);
  observer.observe(node);
  check();
  return {
    update: check,
    destroy: () => observer.disconnect(),
  };
}
