<script lang="ts">
  import { tick, untrack } from 'svelte';
  import { get } from 'svelte/store';
  import { unified } from 'unified';
  import remarkParse from 'remark-parse';
  import remarkFrontmatter from 'remark-frontmatter';
  import remarkGfm from 'remark-gfm';
  import remarkRehype from 'remark-rehype';
  import rehypeRaw from 'rehype-raw';
  import rehypeSlug from 'rehype-slug';
  import rehypeAutolinkHeadings from 'rehype-autolink-headings';
  import rehypeSanitize from 'rehype-sanitize';
  import rehypeStringify from 'rehype-stringify';
  import { doc, comments, suggestions, contributors, outlineItems, activeHeadingId, titleHeadingInView, scrollToAnchorRequest, showSuggestionHistory, reviewPanelOpen, reviewPanelScrollToThread, reviewPanelScrollToSuggestion, showResolvedComments, sidebarOpen, outlinePaneOpen, openThreadRequest, selectedRevision, takeModeSwitchAnchor, currentDocId, savesSettling } from '../lib/stores';
  import { restoreReadAnchor, type ModeSwitchAnchor } from '../lib/modeSwitchAnchor';
  import { imageParameter, viewRevision } from '../lib/revisionView';
  import { activeHeadingAt } from '../lib/outlineTracking';
  import { glideOnChange } from '../lib/columnGlide';
  import type { OutlineItem } from '../lib/types';
  import CommentPopover from './CommentPopover.svelte';
  import { keepPopoverInViewport } from '../lib/popoverPosition';
  import { onAnyOpened, popoverPlacementX, untilDone } from '../lib/popover';
  import { highlightAuthor } from '../lib/contributor';
  import CommentTooltip from './CommentTooltip.svelte';
  import { focusPanel } from '../lib/panelFocus';
  import { takeAnnotationAction } from '../lib/annotationAction';
  import SuggestionPopover from './SuggestionPopover.svelte';
  import {
    type AlsoOnTextLink,
    HIGHLIGHT_SELECTOR,
    enclosingHighlights,
    highlightLinkLabel,
    highlightFinder,
    highlightFragments,
    highlightIds,
    highlightAriaLabel,
    highlightNear,
    innermostHighlight,
    keepingHighlightFocus,
    textOffsetIn,
    makeHighlightFocusable,
    mergeStackedStops,
    stackedStop,
    unmergeStackedStops,
  } from '../lib/nestedHighlights';
  import type { Anchor, AnchorState, Comment, Suggestion } from '../lib/types';
  import { parseAnchorFragment, parseCommentFragment, parseSuggestionFragment, findTextInDom, referenceDefinitionsSource, buildSourceElementIndex, buildTextIndex, scrollToAndHighlight, releaseKeptMarks, wrapRange, type SourceElementBounds, type TextIndex } from '../lib/anchor';
  import { linkBase, revisionImageBase } from '../lib/api';
  import { addDirAuto, addImageParameter, addSourcePositions, headingAnchorOptions, headingAnchorsOutOfTabOrder, rewriteRelativeUrls, sanitizeSchema, wrapTables, wrapTaskCheckboxes } from '../lib/markdown';
  import { clickedMarker, onTaskBox, renderedMarkers, retargetToNearestBox, syncTaskBoxes } from '../lib/taskBoxes';
  import { sameExceptTicks } from '../lib/taskList';
  import { taskToggles } from '../lib/taskSaving';
  import { EDIT_BLOCKED_REASON } from '../lib/docControls';
  import { renderDocument } from '../lib/renderDocument';
  import { locateInDocument } from '../lib/locateInDocument';
  import { handleWorkspaceLinkClick } from '../lib/workspaceLinks';
  import { scrollIntoViewWithOffset } from '../lib/scroll';
  import { brokenImagePlaceholders } from '../lib/brokenImages';
  import { IS_VSO_PUB, landingUrl } from '../lib/vsoPub';
  import { isTapOutsideComposer, touchSelectionAction } from '../lib/touchSelection';
  import {
    assertNoRemoteImages,
    mermaidConfig,
    mermaidErrorMessage,
    readMermaidPalette,
    neutralizeMermaidSource,
    withMermaidLock,
  } from '../lib/mermaidConfig';

  // The document's link reference definitions, so anchors widened over a reference
  // link (`[text][ref]`) resolve even though `exact` doesn't contain `[ref]: ...`.
  // The source fallback is literal text with nothing to expand, and parsing a document
  // that nests too deeply to render would overflow the stack here too.
  const docDefinitions = () => (renderFallback ? '' : referenceDefinitionsSource(get(doc)?.content ?? ''));

  /** Where an anchor's text is in the rendered document. */
  function locateAnchor(
    article: Element,
    anchor: Anchor,
    state: AnchorState | undefined,
    definitions: string,
    sourceIndex?: SourceElementBounds[],
    index?: TextIndex,
  ): Range | null {
    return locateInDocument(article, get(doc)?.content ?? '', anchor, state, definitions, sourceIndex, index);
  }

  // Comments and suggestions are anchored to the latest text. Drawn over an
  // older revision they would mark the wrong words (or nothing), so they are
  // hidden there and the revision strip says where to find them. New ones
  // can't be started either: their anchor would point into old text.
  const isViewingFixedRevision = () => get(selectedRevision) !== null;
  const viewingFixedRevision = $derived($selectedRevision !== null);

  let mermaidModule: typeof import('mermaid') | null = null;
  let mermaidIdCounter = 0;

  let frontmatter = $state<string | null>(null);

  let fmExpanded = $state(false);

  // Reset expanded state whenever the document changes
  $effect(() => {
    frontmatter;
    fmExpanded = false;
  });

  const fmOneLine = $derived(
    frontmatter
      ? frontmatter.split(/\r?\n/).map(l => l.trim()).filter(Boolean).join('  ·  ')
      : ''
  );

  async function ensureMermaid() {
    if (mermaidModule) return mermaidModule.default;
    mermaidModule = await import('mermaid');
    mermaidModule.default.initialize(
      mermaidConfig(
        window.matchMedia('(prefers-color-scheme: dark)').matches,
        readMermaidPalette(getComputedStyle(document.documentElement)),
      ),
    );
    return mermaidModule.default;
  }

  // One pass at a time across every view: assertNoRemoteImages parses with the
  // same shared diagram db that mermaid.render draws from.
  function renderMermaidBlocks(): Promise<void> {
    return withMermaidLock(renderMermaidBlocksNow);
  }

  async function renderMermaidBlocksNow() {
    if (!contentEl) return;

    const codeBlocks = contentEl.querySelectorAll('pre > code.language-mermaid');
    if (codeBlocks.length === 0) return;

    const mermaid = await ensureMermaid();

    for (const code of codeBlocks) {
      const pre = code.parentElement!;
      // Already failed; the block is re-created when the document changes.
      if (pre.classList.contains('mermaid-error')) continue;
      const source = code.textContent || '';
      if (!source.trim()) continue;

      const id = `mermaid-${++mermaidIdCounter}`;
      let safeSource = '';
      try {
        safeSource = neutralizeMermaidSource(source);
        await assertNoRemoteImages(mermaid, safeSource, window.location.href);
        const { svg, bindFunctions } = await mermaid.render(id, safeSource);
        const container = document.createElement('div');
        container.className = 'mermaid-diagram';
        // Keep the fence's source range, so a place in it survives a mode
        // switch (see modeSwitchAnchor.ts).
        for (const attr of ['data-source-start', 'data-source-end']) {
          const v = pre.getAttribute(attr);
          if (v !== null) container.setAttribute(attr, v);
        }
        container.innerHTML = svg;
        pre.replaceWith(container);
        bindFunctions?.(container);
      } catch (err) {
        console.error('[verso] Mermaid rendering failed:', err);
        // Keep the source visible and label it with the error. The message goes
        // in an attribute shown via CSS ::before, so no text nodes are added
        // and comment anchoring offsets are unaffected.
        pre.classList.add('mermaid-error');
        pre.setAttribute('data-mermaid-error', mermaidErrorMessage(err, safeSource));
      }
    }
  }

  function updateOutline() {
    if (!contentEl) {
      outlineItems.set([]);
      return;
    }
    const prose = contentEl.querySelector('.prose');
    if (!prose) {
      outlineItems.set([]);
      return;
    }

    const items: OutlineItem[] = [];

    // Split top-level prose children into sections divided by <hr> elements.
    // Each section carries the HR element that precedes it (null for the first).
    const sections: { hr: HTMLElement | null; elements: HTMLElement[] }[] = [];
    let currentElements: HTMLElement[] = [];
    let lastHr: HTMLElement | null = null;

    for (const child of prose.children) {
      const el = child as HTMLElement;
      if (el.tagName === 'HR') {
        sections.push({ hr: lastHr, elements: currentElements });
        currentElements = [];
        lastHr = el;
      } else {
        currentElements.push(el);
      }
    }
    sections.push({ hr: lastHr, elements: currentElements });

    // Only synthesize first-line entries when the document uses HR section breaks.
    const hasHrs = sections.length > 1;

    // sectionNumber counts non-empty sections in document order so fallback
    // labels like "Section 2" are not offset by an empty initial section when
    // the document opens with a leading `---`.
    let sectionNumber = 0;

    // Tags whose textContent should not be used as a first-line outline label
    // (code fences, tables, figures). Sections whose first meaningful content
    // is one of these fall back to "Section N". A table sits in a .table-scroll div.
    const SKIP_TEXT_TAGS = new Set(['PRE', 'TABLE', 'FIGURE']);

    for (const { hr, elements } of sections) {
      // Suppress the break if nothing has been pushed yet — an opening `---`
      // in the document would otherwise produce a leading divider in the outline.
      if (hr && items.length > 0) {
        items.push({ type: 'break' });
      }

      // Don't count the empty implicit section that precedes a leading `---`;
      // it produces no outline entry and would offset all subsequent labels.
      if (hr !== null || elements.length > 0) {
        sectionNumber++;
      }

      // querySelectorAll each section's elements to catch headings nested
      // inside raw-HTML wrappers (e.g. <div> blocks), matching old behavior.
      const headings: HTMLElement[] = [];
      for (const el of elements) {
        if (/^H[1-4]$/.test(el.tagName)) {
          headings.push(el);
        } else {
          headings.push(...Array.from(el.querySelectorAll('h1, h2, h3, h4')) as HTMLElement[]);
        }
      }

      if (headings.length > 0) {
        for (const el of headings) {
          const level = parseInt(el.tagName[1]) as 1 | 2 | 3 | 4;
          const clone = el.cloneNode(true) as HTMLElement;
          clone.querySelector('a.heading-anchor')?.remove();
          const text = clone.textContent?.trim() ?? '';
          if (el.id) items.push({ type: 'heading', level, text, id: el.id });
        }
      } else if (hasHrs) {
        // Synthesize a first-line entry for heading-free sections.
        // Skip non-text blocks (pre/table/figure) — their content is not a
        // useful label; such sections fall back to "Section N".
        let text = `Section ${sectionNumber}`;
        for (const el of elements) {
          if (SKIP_TEXT_TAGS.has(el.tagName) || el.classList.contains('table-scroll')) continue;
          const t = el.textContent?.trim();
          if (t) {
            const chars = [...t];
            text = chars.length > 50 ? chars.slice(0, 50).join('') + '…' : t;
            break;
          }
        }

        // Prefer the preceding HR as the scroll target so clicking jumps to
        // the section boundary. The firstTextEl fallback only applies for the
        // first section (where hr is null); elements[0] covers empty sections.
        const anchorEl: HTMLElement | null =
          hr ??
          elements.find(el => !!el.textContent?.trim()) ??
          elements[0] ??
          null;
        if (anchorEl) {
          if (!anchorEl.id) {
            anchorEl.id = `verso-section-${sectionNumber}`;
          }
          items.push({ type: 'first-line', text, id: anchorEl.id });
        }
      }
    }

    outlineItems.set(items);
  }

  let titleObserver: IntersectionObserver | null = null;
  // Cached heading list so updateActiveHeading() avoids re-querying the DOM on every scroll.
  let observedHeadings: HTMLElement[] = [];
  let stopHeadingTracking: (() => void) | null = null;

  function updateActiveHeading(scrollRoot: HTMLElement | null) {
    const rootRect = scrollRoot?.getBoundingClientRect() ?? { top: 0, bottom: window.innerHeight };
    // Only a view that can scroll has an end to reach; a short document that
    // fits on screen goes by the reading line like any other.
    const atEnd = scrollRoot
      ? scrollRoot.scrollHeight > scrollRoot.clientHeight + 2 &&
        scrollRoot.scrollTop + scrollRoot.clientHeight >= scrollRoot.scrollHeight - 2
      : document.documentElement.scrollHeight > window.innerHeight + 2 &&
        window.scrollY + window.innerHeight >= document.documentElement.scrollHeight - 2;
    const next = activeHeadingAt(
      observedHeadings.map(h => ({ id: h.id, top: h.getBoundingClientRect().top })),
      { top: rootRect.top, bottom: rootRect.bottom, atEnd },
    );
    if (get(activeHeadingId) !== next) activeHeadingId.set(next);
  }

  // Follows the scroll position rather than heading visibility, so the active
  // section stays right through long stretches with no heading on screen and
  // doesn't jump ahead to a heading just peeking in at the bottom.
  function setupHeadingObserver() {
    stopHeadingTracking?.();
    stopHeadingTracking = null;

    if (!contentEl) return;
    observedHeadings = Array.from(contentEl.querySelectorAll<HTMLElement>('.prose h1[id], .prose h2[id], .prose h3[id], .prose h4[id]'));
    if (!observedHeadings.length) {
      activeHeadingId.set(null);
      return;
    }

    const scrollRoot = contentEl.closest('.content-area') as HTMLElement | null;
    let frame = 0;
    const schedule = () => {
      if (!frame) frame = requestAnimationFrame(() => { frame = 0; updateActiveHeading(scrollRoot); });
    };
    const target: EventTarget = scrollRoot ?? window;
    target.addEventListener('scroll', schedule, { passive: true });
    window.addEventListener('resize', schedule);
    // Headings also move without a scroll: diagrams and images render after
    // this runs, and panels opening reflow the column.
    const resizeObserver = typeof ResizeObserver !== 'undefined' ? new ResizeObserver(schedule) : null;
    resizeObserver?.observe(contentEl);
    stopHeadingTracking = () => {
      target.removeEventListener('scroll', schedule);
      window.removeEventListener('resize', schedule);
      resizeObserver?.disconnect();
      if (frame) cancelAnimationFrame(frame);
    };

    updateActiveHeading(scrollRoot);
  }

  // Tracks the first H1 (the source of `doc.title`) for the top bar. Kept
  // apart from the outline observer: the title heading may lack an id, and
  // the bar needs "still on screen", not "which section is active".
  function setupTitleObserver() {
    titleObserver?.disconnect();
    titleObserver = null;
    const h1 = contentEl?.querySelector<HTMLElement>('.prose h1');
    if (!contentEl || !h1) {
      titleHeadingInView.set(false);
      return;
    }
    const scrollRoot = contentEl.closest('.content-area') as HTMLElement | null;
    // Seed synchronously so the bar doesn't flash the title before the
    // observer's first callback.
    const rect = h1.getBoundingClientRect();
    const rootRect = scrollRoot?.getBoundingClientRect() ?? { top: 0, bottom: window.innerHeight };
    titleHeadingInView.set(rect.bottom > rootRect.top && rect.top < rootRect.bottom);
    titleObserver = new IntersectionObserver(
      (entries) => {
        const entry = entries[entries.length - 1];
        if (entry) titleHeadingInView.set(entry.isIntersecting);
      },
      { root: scrollRoot, threshold: 0 },
    );
    titleObserver.observe(h1);
  }

  let renderedHtml = $state('');
  // The document nests too deeply to render, so its source is shown instead.
  let renderFallback = $state(false);
  // Plain let — bind:this sets this directly; $state not needed for DOM refs.
  let contentEl: HTMLElement;
  let flashClass = $state('');
  let selection: { x: number; y: number; text: string; start: number; end: number; renderedContext: string; selectionOffset: number; positionBelow: boolean; headingId: string | null; range: Range } | null = $state(null);
  // Whether the comment/suggest composer is open for the current selection. While
  // true, `selection.range` is wrapped in a `mark.pending-comment-hl` so the text
  // stays visibly highlighted after focus moves into the composer's textarea and
  // the browser drops its native selection painting.
  let composerOpen = $state(false);
  let anchoredComments: Comment[] = $state([]);
  let activeThreadRootIds: Set<string> = $state(new Set());
  // Re-derived whenever $comments or activeThreadRootIds changes, so replies added to
  // the comments store after posting and WebSocket-pushed replies both appear without
  // a page refresh.
  let activeThread = $derived(
    activeThreadRootIds.size > 0
      ? [...new Map(
            $comments
              .filter(c => activeThreadRootIds.has(c.id) || (c.thread_id != null && activeThreadRootIds.has(c.thread_id)))
              .map(c => [c.id, c])
          ).values()]
          .sort((a, b) => a.created_at.localeCompare(b.created_at))
      : []
  );
  let popoverPos: { x: number; y: number; bottom: number | null; width: number } | null = $state(null);

  // Derived from $suggestions so both highlightSuggestions branches share one source of truth.
  let pendingSuggestions = $derived($suggestions.filter((x: Suggestion) => x.status === 'pending'));
  let activeSuggestion: Suggestion | null = $state(null);
  let suggestionPopoverPos: { x: number; y: number; bottom: number | null; width: number } | null = $state(null);

  // Highlights enclosing the one whose popover is open, linked from that popover
  // so an outer comment stays reachable when a nested suggestion covers it.
  let alsoOnText: AlsoOnTextLink[] = $state([]);
  // How to open each highlight mark's popover; marks are recreated on every
  // highlight pass, so the old entries are collected with them.
  let highlightOpeners = new WeakMap<HTMLElement, () => void>();
  // Finds the open popover's highlight, to follow it on scroll and return
  // focus to it on close. A finder rather than the element: a highlight pass
  // replaces every mark.
  let popoverHighlight: ((root: Element) => HTMLElement | null) | null = null;

  /**
   * The mark itself while it's in the document; after a highlight pass
   * replaces it, the first mark for the same item. An anchor that crosses
   * paragraphs or inline boundaries has several marks, and the clicked one
   * may not be the first.
   */
  function trackHighlight(mark: HTMLElement): (root: Element) => HTMLElement | null {
    const find = highlightFinder(mark);
    return root => (mark.isConnected && root.contains(mark) ? mark : find(root));
  }

  function popoverReturnFocus(): HTMLElement | null {
    const mark = contentEl && popoverHighlight ? popoverHighlight(contentEl) : null;
    if (!mark) {
      // Already gone: the nearest one instead, or, if none is drawn yet,
      // whatever the redraw leaves.
      scheduleFocusRecovery();
      return nearHighlight();
    }
    // Comment and suggestion marks are focusable; a kept flash mark (a
    // resolved thread's anchor) isn't until focus lands on it here.
    if (!mark.hasAttribute('tabindex')) mark.tabIndex = -1;
    // A highlight merged into a stack's one stop: back to that stop.
    return stackedStop(mark);
  }

  /**
   * Where the popover sits in tab order: its highlight's tab stop. A click on
   * a split highlight's later fragment (tabindex -1) anchors the popover
   * there for Escape, but Tab order follows the highlight's first fragment.
   */
  function popoverTabAnchor(): HTMLElement | null {
    const mark = popoverReturnFocus();
    if (!mark || mark.tabIndex === 0 || !contentEl || !mark.matches(HIGHLIGHT_SELECTOR)) return mark;
    const first = highlightFinder(mark)(contentEl);
    return first && first.tabIndex === 0 ? first : mark;
  }

  // The highlight a reader is on: the last one focused or opened, and where it
  // started in the text. When it goes away (its suggestion accepted or
  // rejected, its thread resolved), focus moves to the nearest highlight
  // rather than falling to <body>. Cleared once the reader moves on.
  // `ids` are its comment or suggestion ids: only the reader's own action on
  // them (see annotationAction) may move focus into the review panel, so a
  // remote change that removes the last highlight leaves focus alone.
  let lastHighlight: { mark: HTMLElement; offset: number; ids: string[]; find: (root: Element) => HTMLElement | null } | null = null;

  function rememberHighlight(mark: HTMLElement) {
    const article = contentEl?.querySelector('.prose');
    lastHighlight = article?.contains(mark)
      ? { mark, offset: textOffsetIn(article, mark), ids: highlightIds(mark), find: highlightFinder(mark) }
      : null;
  }

  /** The same highlight redrawn, else the nearest one to where it was. */
  function nearHighlight(): HTMLElement | null {
    const article = contentEl?.querySelector('.prose');
    if (!lastHighlight || !article) return null;
    // The same highlight, if a redraw merged it into a stack: the stack's stop.
    const same = lastHighlight.find(article);
    return same ? stackedStop(same) : highlightNear(article, lastHighlight.offset);
  }

  $effect(() => {
    const onFocusIn = (e: FocusEvent) => {
      const t = e.target;
      if (t instanceof HTMLElement && t.matches(HIGHLIGHT_SELECTOR) && contentEl?.contains(t)) rememberHighlight(t);
      // Its popover belongs to it; anything else means the reader moved on.
      else if (!(t instanceof Element && t.closest('.popover-anchor'))) lastHighlight = null;
    };
    // Focus that falls to <body> (a click on plain text) fires no focusin.
    const onPointerDown = (e: PointerEvent) => {
      const t = e.target;
      if (t instanceof Element && (t.closest('.popover-anchor') || t.closest(HIGHLIGHT_SELECTOR))) return;
      lastHighlight = null;
    };
    document.addEventListener('focusin', onFocusIn, true);
    document.addEventListener('pointerdown', onPointerDown, true);
    return () => {
      document.removeEventListener('focusin', onFocusIn, true);
      document.removeEventListener('pointerdown', onPointerDown, true);
    };
  });

  // After a redraw (a frame, so the comment and suggestion passes have both
  // run), move focus that fell to <body> with its highlight to the nearest one,
  // or into the review panel when no highlight is left.
  let focusRecoveryFrame = 0;
  function scheduleFocusRecovery() {
    if (focusRecoveryFrame) return;
    focusRecoveryFrame = requestAnimationFrame(() => {
      focusRecoveryFrame = 0;
      const active = document.activeElement;
      if (!lastHighlight || lastHighlight.mark.isConnected || (active && active !== document.body)) return;
      // Only the reader's own Accept/Reject/Resolve may scroll to the nearest
      // highlight or pull focus into Review; after a remote change the reader
      // may be reading elsewhere, so focus moves without scrolling.
      const byReader = takeAnnotationAction(lastHighlight.ids);
      const target = nearHighlight();
      if (target) target.focus({ preventScroll: !byReader });
      else if (byReader && get(reviewPanelOpen)) focusPanel('review');
    });
  }
  $effect(() => () => { if (focusRecoveryFrame) cancelAnimationFrame(focusRecoveryFrame); });

  // The popover is fixed-position, so keep it beside its highlight while the
  // document scrolls (nothing blocks scrolling now that there's no backdrop),
  // and close it once the highlight scrolls out of view.
  const popoverOpen = $derived((activeThread.length > 0 && !!popoverPos) || (!!activeSuggestion && !!suggestionPopoverPos));
  $effect(() => {
    if (!popoverOpen) return;
    const scroller = contentEl?.closest('.content-area');
    if (!scroller) return;
    let frame = 0;
    const follow = () => {
      frame = 0;
      const mark = contentEl && popoverHighlight ? popoverHighlight(contentEl) : null;
      // Don't close while the user is typing in the popover: opening the
      // on-screen keyboard to reply can scroll the highlight away mid-reply.
      // keepPopoverInViewport keeps it on screen meanwhile. Only an editable
      // field counts; the dialog itself has focus whenever a popover opens.
      const typing = !!document.activeElement?.matches(
        '.popover-anchor :is(textarea, input, [contenteditable]:not([contenteditable="false"]))',
      );
      if (!mark) {
        // The highlight is gone (the document re-rendered under it), so
        // there's nothing left to follow: close rather than float.
        if (!typing) {
          closeCommentPopover();
          closeSuggestionPopover();
        }
        return;
      }
      const rect = mark.getBoundingClientRect();
      const view = scroller.getBoundingClientRect();
      if (!typing && (rect.bottom < view.top || rect.top > view.bottom)) {
        closeCommentPopover();
        closeSuggestionPopover();
        return;
      }
      const pos = popoverPosFor(mark);
      if (popoverPos) popoverPos = pos;
      if (suggestionPopoverPos) suggestionPopoverPos = pos;
    };
    const onScroll = (e: Event) => {
      // The popover's own thread scrolling doesn't move the highlight.
      if (e.target instanceof Element && e.target.closest('.popover-anchor')) return;
      if (!frame) frame = requestAnimationFrame(follow);
    };
    // Capture: scroll events don't bubble, and a highlight inside a code block
    // or table that scrolls horizontally moves without .content-area scrolling.
    scroller.addEventListener('scroll', onScroll, { passive: true, capture: true });
    return () => {
      scroller.removeEventListener('scroll', onScroll, { capture: true });
      if (frame) cancelAnimationFrame(frame);
    };
  });

  // An older revision has no highlights to anchor a popover or a new comment to.
  $effect(() => {
    if (!viewingFixedRevision) return;
    cancelPendingThreadOpen();
    closeCommentPopover();
    closeSuggestionPopover();
    selection = null;
    composerOpen = false;
  });

  // Opening the outline, history, or review panel closes any popover,
  // whatever opened it (toolbar, keyboard shortcut, deep link).
  $effect(() =>
    onAnyOpened([outlinePaneOpen, sidebarOpen, reviewPanelOpen], () => {
      cancelPendingThreadOpen();
      closeCommentPopover();
      closeSuggestionPopover();
    }),
  );

  // popoverHighlight isn't cleared on close: the closing popover reads it
  // (returnFocus) as it unmounts, after these run. Every other read is gated
  // on a popover being open, and opening one always sets it.
  function closeCommentPopover() {
    activeThreadRootIds = new Set();
    popoverPos = null;
    releaseKeptMarks(keptAnchorMarks);
    keptAnchorMarks = [];
  }

  // Marks a popover is anchored to when its thread has no comment highlight
  // (a resolved thread opened from the Review panel or a link): the flash
  // marks of scrollToAndHighlight, kept for as long as the popover is open.
  let keptAnchorMarks: HTMLElement[] = [];

  function closeSuggestionPopover() {
    activeSuggestion = null;
    suggestionPopoverPos = null;
  }

  /** Open `mark`'s popover, closing any other, and link the highlights around it. */
  function openHighlight(mark: HTMLElement) {
    const open = highlightOpeners.get(mark);
    if (!open) return;
    // The reader chose this highlight; a link still scrolling mustn't replace it.
    cancelPendingThreadOpen();
    closeCommentPopover();
    closeSuggestionPopover();
    alsoOnText = linksAround(mark);
    popoverHighlight = trackHighlight(mark);
    rememberHighlight(mark);
    open();
    // Reopening the popover that's already open (Enter on its highlight after
    // Shift+Tab back out of it) keeps it mounted, so it doesn't take focus.
    void tick().then(() => {
      if (document.activeElement !== mark) return;
      document.querySelector<HTMLElement>('.popover-anchor .popover')?.focus({ preventScroll: true });
    });
  }

  /** "Also on this text" links for the highlights enclosing `mark`. */
  function linksAround(mark: HTMLElement): AlsoOnTextLink[] {
    return enclosingHighlights(mark, contentEl ?? null)
      .filter(m => highlightOpeners.has(m))
      .map(m => {
        const find = highlightFinder(m);
        return { label: highlightLinkLabel(m), open: () => openHighlightFromLink(find) };
      });
  }

  /**
   * Follow an "Also on this text" link; the popover that replaces the current
   * one takes focus when it mounts (see Popover). The link finds its highlight
   * when clicked rather than holding the element: a highlight pass while the
   * popover is open replaces every mark.
   */
  function openHighlightFromLink(find: (root: Element) => HTMLElement | null) {
    const mark = contentEl ? find(contentEl) : null;
    if (!mark) {
      closeCommentPopover();
      closeSuggestionPopover();
      return;
    }
    openHighlight(mark);
  }

  /** Click handler for a highlight mark: nested marks all see the click, only the innermost acts. */
  function handleHighlightClick(e: MouseEvent, mark: HTMLElement) {
    if (onTaskBox(e.target) || innermostHighlight(e.target) !== mark) return;
    openHighlight(mark);
  }

  /**
   * Popover position and width for a highlight: the right margin when there's
   * room, else beside the highlight, kept within the content area.
   */
  function popoverPosFor(mark: HTMLElement): { x: number; y: number; bottom: number | null; width: number } {
    const highlight = mark.getBoundingClientRect();
    const column = contentEl?.querySelector('.prose')?.getBoundingClientRect();
    // .content-area starts and ends where docked side panels begin.
    const area = contentEl?.closest('.content-area')?.getBoundingClientRect();
    const { left, width } = popoverPlacementX({
      highlightRight: highlight.right,
      columnRight: column ? column.right : null,
      boundsLeft: area ? area.left : 0,
      boundsRight: area ? area.right : window.innerWidth,
      viewportWidth: window.innerWidth,
    });
    // Where the popover would sit over the highlight (a phone, a narrow window),
    // it opens beside it vertically instead; see placePopover.
    // An anchor across paragraphs has a mark per fragment: weigh them all, so
    // the popover clears the whole passage, not just the clicked piece.
    const span = fragmentsOf(mark).reduce(
      (acc, m) => {
        const r = m.getBoundingClientRect();
        return { top: Math.min(acc.top, r.top), bottom: Math.max(acc.bottom, r.bottom), left: Math.min(acc.left, r.left), right: Math.max(acc.right, r.right) };
      },
      { top: highlight.top, bottom: highlight.bottom, left: highlight.left, right: highlight.right },
    );
    const covers = left < span.right && left + width > span.left;
    return covers
      ? { x: left, y: span.top, bottom: span.bottom, width }
      : { x: left, y: highlight.top, bottom: null, width };
  }

  /** Every mark drawn for the same item as `mark` (one per fragment of its anchor). */
  function fragmentsOf(mark: HTMLElement): HTMLElement[] {
    if (keptAnchorMarks.includes(mark)) return keptAnchorMarks.filter(m => m.isConnected);
    const root = contentEl;
    if (!root) return [mark];
    if (mark.classList.contains('suggestion-hl')) {
      return Array.from(root.querySelectorAll<HTMLElement>(`mark.suggestion-hl[data-suggestion-id="${CSS.escape(mark.dataset.suggestionId ?? '')}"]`));
    }
    if (mark.classList.contains('comment-hl')) {
      // The open thread's roots, or the clicked mark's. A stretch another comment
      // overlaps is drawn with a longer id list ("a,b"), so match any shared id.
      const idsOf = (m: HTMLElement) => (m.dataset.commentIds ?? '').split(',').filter(Boolean);
      const ids = activeThreadRootIds.size ? activeThreadRootIds : new Set(idsOf(mark));
      return Array.from(root.querySelectorAll<HTMLElement>('mark.comment-hl')).filter(m => idsOf(m).some(id => ids.has(id)));
    }
    return [mark];
  }

  /** Enter or Space on a focused highlight (focus returns there when its popover closes) reopens it. */
  function handleHighlightKeydown(e: KeyboardEvent, mark: HTMLElement) {
    if ((e.key !== 'Enter' && e.key !== ' ') || e.target !== mark) return;
    e.preventDefault();
    openHighlight(mark);
  }

  // Returns a clamped center X so an element of `elementWidth` stays fully within the viewport.
  // Falls back to viewport center when the viewport is narrower than the element.
  function clampToViewport(centerX: number, elementWidth: number): number {
    const margin = 8;
    const half = elementWidth / 2;
    const lo = half + margin;
    const hi = window.innerWidth - half - margin;
    return hi < lo ? window.innerWidth / 2 : Math.max(lo, Math.min(centerX, hi));
  }

  // Remark plugin: reads the yaml/toml node typed by remark-frontmatter and stores
  // its value in the `frontmatter` reactive variable. The node is not removed here;
  // remarkRehype strips it when converting the AST to rehype.
  function extractFrontmatter() {
    return (tree: any) => {
      const node = tree.children?.[0];
      if (node && (node.type === 'yaml' || node.type === 'toml') && node.value) {
        frontmatter = node.value;
      } else {
        frontmatter = null;
      }
    };
  }

  const processor = unified()
    .use(remarkParse)
    .use(remarkFrontmatter, ['yaml', 'toml'])
    .use(extractFrontmatter)
    .use(remarkGfm)
    .use(remarkRehype, { allowDangerousHtml: true })
    .use(rehypeRaw)
    .use(addSourcePositions)
    .use(rehypeSlug)
    .use(rehypeAutolinkHeadings, headingAnchorOptions)
    .use(addImageParameter(imageParameter, () => revisionImageBase(get(currentDocId), get(doc))))
    .use(rewriteRelativeUrls(() => linkBase(get(currentDocId), get(doc))))
    .use(rehypeSanitize, sanitizeSchema)
    .use(headingAnchorsOutOfTabOrder)
    // After sanitizing, so direction follows only the content that is rendered.
    .use(addDirAuto)
    .use(wrapTables)
    .use(wrapTaskCheckboxes)
    .use(rehypeStringify);

  // Group comments by unique anchor text + position, then highlight each group once
  function highlightComments() {
    if (contentEl) keepingHighlightFocus(contentEl, drawComments);
    // Here, not at the end of the pass: a pass that returns early (the last
    // one gone, an old revision) must still give back merged stops.
    labelHighlights();
    scheduleFocusRecovery();
  }

  function drawComments() {
    if (!contentEl) return;

    // Remove old highlights
    contentEl.querySelectorAll('mark.comment-hl').forEach(m => {
      const parent = m.parentNode;
      if (parent) {
        while (m.firstChild) parent.insertBefore(m.firstChild, m);
        parent.removeChild(m);
        parent.normalize();
      }
    });

    if (anchoredComments.length === 0 || isViewingFixedRevision()) return;

    // Group comments by source position + exact text so that two comments at the same
    // anchor location share one mark, while comments at different locations are kept
    // separate even when their exact text is identical.
    const groups = new Map<string, Comment[]>();
    for (const c of anchoredComments) {
      if (!c.anchor?.exact) continue;
      const key = `${c.anchor.start}\0${c.anchor.end}\0${c.anchor.exact}`;
      const group = groups.get(key) || [];
      group.push(c);
      groups.set(key, group);
    }

    const article = contentEl.querySelector('.prose');
    if (!article) return;

    // Precompute source-position element bounds once per pass; valid for the entire
    // loop because wrapRange only splits text nodes, not element attributes.
    const sourceIndex = buildSourceElementIndex(article);
    // Build text index once; rebuild only after a successful wrapRange, since that
    // is the only operation that splits text nodes and invalidates cached offsets.
    let index = buildTextIndex(article);
    // The document body hasn't rendered into the DOM yet — every anchor would
    // (correctly, but noisily) fail to match, so skip the pass entirely.
    if (index.textNodes.length === 0) return;
    const definitions = docDefinitions();

    for (const [, group] of groups) {
      // One that is stale has the offsets and context it had before. Those of one that is
      // attached are for the text as it is now.
      const comment = group.find(c => (c.anchor_state ?? 'attached') === 'attached') ?? group[0];
      const anchor = comment.anchor!;
      const exact = anchor.exact;
      const range = locateAnchor(article, anchor, comment.anchor_state, definitions, sourceIndex, index);
      if (!range) {
        console.warn('highlightComments: anchor not found in rendered document', group.map(c => c.id), exact);
        continue;
      }

      try {
        const onClick = (mark: HTMLElement) => {
          // Include replies (which are filtered out of anchoredComments) by looking up
          // all comments that share a thread_id with any root in this group.
          const rootIds = new Set(group.map(c => c.id));
          activeThreadRootIds = rootIds;
          popoverPos = popoverPosFor(mark);
        };
        makeHighlightFocusable(wrapRange(range, () => {
          const mark = document.createElement('mark');
          mark.className = 'comment-hl';
          mark.dataset.commentIds = group.map(c => c.id).join(',');
          mark.dataset.contributors = group.map(c => c.contributor).join(',');
          highlightOpeners.set(mark, () => onClick(mark));
          mark.addEventListener('click', e => handleHighlightClick(e, mark));
          mark.addEventListener('keydown', e => handleHighlightKeydown(e, mark));
          return mark;
        }));
        index = buildTextIndex(article);
      } catch (e) {
        console.warn('highlightComments: could not highlight comment', group[0].id, e);
      }
    }
  }

  function highlightSuggestions() {
    if (contentEl) keepingHighlightFocus(contentEl, drawSuggestions);
    // Here, not at the end of the pass: a pass that returns early (the last
    // one gone, an old revision) must still give back merged stops.
    labelHighlights();
    scheduleFocusRecovery();
  }

  function drawSuggestions() {
    if (!contentEl) return;

    contentEl.querySelectorAll('mark.suggestion-hl').forEach(m => {
      const parent = m.parentNode;
      if (parent) {
        while (m.firstChild) parent.insertBefore(m.firstChild, m);
        parent.removeChild(m);
        parent.normalize();
      }
    });

    const visible = $showSuggestionHistory
      ? $suggestions.filter(s => s.anchor?.exact)
      : pendingSuggestions.filter(s => s.anchor?.exact);

    if (visible.length === 0 || isViewingFixedRevision()) return;

    const article = contentEl.querySelector('.prose');
    if (!article) return;

    // Precompute source-position element bounds once per pass.
    const sourceIndex = buildSourceElementIndex(article);
    // Build text index once; rebuild only after a successful wrapRange.
    let index = buildTextIndex(article);
    // The document body hasn't rendered into the DOM yet — every anchor would
    // (correctly, but noisily) fail to match, so skip the pass entirely.
    if (index.textNodes.length === 0) return;
    const definitions = docDefinitions();

    for (const s of visible) {
      const exact = s.anchor.exact;
      const range = locateAnchor(article, s.anchor, s.anchor_state, definitions, sourceIndex, index);
      if (!range) {
        console.warn('highlightSuggestions: anchor not found in rendered document', s.id, exact);
        continue;
      }

      try {
        const onClick = (mark: HTMLElement) => {
          activeSuggestion = s;
          suggestionPopoverPos = popoverPosFor(mark);
        };
        makeHighlightFocusable(wrapRange(range, () => {
          const mark = document.createElement('mark');
          mark.className = `suggestion-hl suggestion-hl-${s.status}`;
          mark.dataset.suggestionId = s.id;
          mark.dataset.contributors = s.contributor;
          mark.dataset.status = s.status;
          highlightOpeners.set(mark, () => onClick(mark));
          mark.addEventListener('click', e => handleHighlightClick(e, mark));
          mark.addEventListener('keydown', e => handleHighlightKeydown(e, mark));
          return mark;
        }));
        index = buildTextIndex(article);
      } catch (e) {
        console.warn('highlightSuggestions: could not highlight suggestion', s.id, e);
      }
    }
  }

  /** Name each highlight's kind and author(s), e.g. "Comment by Alice Example". */
  function labelHighlights() {
    if (!contentEl) return;
    const people = get(contributors);
    // A comment or suggestion from a first-time contributor can arrive over the
    // WebSocket before the contributors list is refetched, so prefer the name
    // embedded in the item itself and fall back to the contributors store.
    const embedded = new Map<string, string>();
    for (const item of [...anchoredComments, ...get(suggestions)]) {
      if (item.contributor_name && !embedded.has(item.contributor)) {
        embedded.set(item.contributor, item.contributor_name);
      }
    }
    const nameOf = (id: string) => highlightAuthor(id, people, embedded.get(id));
    const namesOf = (mark: HTMLElement) =>
      [...new Set((mark.dataset.contributors ?? '').split(',').filter(Boolean))].map(nameOf).join(', ') || 'unknown';
    // Stops merged on the last pass come back, to be merged again below.
    unmergeStackedStops(contentEl);
    // The tab stop (role=button) also gets the kind in its accessible name.
    // Its text is every fragment's: a split highlight's first mark holds only
    // its first paragraph or the text before an inline code span.
    const label = (m: HTMLElement) => {
      if (m.getAttribute('role') !== 'button') return;
      const text = highlightFragments(contentEl!, m).map(f => f.textContent ?? '').join(' ');
      m.setAttribute('aria-label', highlightAriaLabel(m.title, text));
    };
    contentEl.querySelectorAll<HTMLElement>('mark.comment-hl').forEach(m => {
      const count = (m.dataset.commentIds ?? '').split(',').filter(Boolean).length;
      m.title = `${count > 1 ? `${count} comments` : 'Comment'} by ${namesOf(m)}`;
      label(m);
    });
    contentEl.querySelectorAll<HTMLElement>('mark.suggestion-hl').forEach(m => {
      const status = m.dataset.status;
      const suffix = status && status !== 'pending' ? ` (${status.replaceAll('_', ' ')})` : '';
      m.title = `Suggested edit by ${namesOf(m)}${suffix}`;
      label(m);
    });
    // A comment and a suggestion on the same words are one tab stop.
    mergeStackedStops(contentEl);
  }

  function handleFragmentAnchor() {
    const hash = window.location.hash;
    if (!hash) return;

    // Comment deep link: #comment=<id>
    const commentId = parseCommentFragment(hash);
    if (commentId) {
      const allC = get(comments);
      if (allC.length === 0) {
        // Comments not loaded yet — defer until they arrive
        pendingCommentFragment = commentId;
        return;
      }
      handleCommentDeepLink(commentId, allC);
      return;
    }

    // Non-comment hash — clear any pending comment deep link
    pendingCommentFragment = null;

    // Suggestion deep link: #suggestion=<id>
    pendingSuggestionFragment = parseSuggestionFragment(hash);
    if (pendingSuggestionFragment) {
      // Otherwise once they are loaded.
      if (get(suggestions).length > 0) followSuggestionFragment();
      return;
    }

    const anchor = parseAnchorFragment(hash);
    if (anchor) {
      // Text-anchor deep link: #anchor=...&prefix=...&suffix=...
      const article = contentEl?.querySelector('.prose');
      if (!article) return;
      const range = findTextInDom(article, anchor.exact, anchor.prefix, anchor.suffix, undefined, docDefinitions());
      if (range) {
        scrollToAndHighlight(range);
      }
    } else {
      // Heading slug anchor: #my-heading
      const slug = decodeURIComponent(hash.slice(1));
      const el = contentEl?.querySelector(`#${CSS.escape(slug)}`);
      if (el) {
        scrollIntoViewWithOffset(el);
      }
    }
  }

  // Plain let — only written in callbacks, never read in the template; $state not needed.
  let pendingCommentFragment: string | null = null;
  let pendingSuggestionFragment: string | null = null;

  function followSuggestionFragment() {
    const id = pendingSuggestionFragment;
    pendingSuggestionFragment = null;
    // The URL may have changed while the suggestions were loading.
    if (id && parseSuggestionFragment(window.location.hash) === id) void handleSuggestionDeepLink(id);
  }

  /** Scroll to a suggestion and open its popover, or its card in the review
   *  panel if it has no highlight. */
  async function handleSuggestionDeepLink(id: string) {
    cancelPendingThreadOpen();
    const seq = threadOpenSeq;
    const suggestion = get(suggestions).find(s => s.id === id);
    if (!suggestion) return;
    // As for comments, only the latest text has the highlight.
    if (isViewingFixedRevision()) await viewRevision(null).catch(() => {});
    if (suggestion.status !== 'pending') showSuggestionHistory.set(true);
    // One tick renders, the next highlights.
    await tick();
    await tick();
    if (seq !== threadOpenSeq || isViewingFixedRevision()) return;
    const findMark = () => contentEl?.querySelector<HTMLElement>(`mark.suggestion-hl[data-suggestion-id="${CSS.escape(id)}"]`);
    const article = contentEl?.querySelector('.prose');
    const range = findMark() && article ? locateAnchor(article, suggestion.anchor, suggestion.anchor_state, docDefinitions()) : null;
    if (!range) {
      reviewPanelOpen.set(true);
      reviewPanelScrollToSuggestion.set(id);
      return;
    }
    onceScrolledTo(scrollToAndHighlight(range)[0], untilDone(() => {
      if (seq !== threadOpenSeq) return true;
      const mark = findMark();
      if (mark) openHighlight(mark);
      return !!mark;
    }));
  }

  function openReviewPanelForThread(root: Comment) {
    // Ensure resolved threads are visible if this comment is resolved.
    if (root.status === 'resolved') showResolvedComments.set(true);
    reviewPanelOpen.set(true);
    reviewPanelScrollToThread.set(root.id);
  }

  // A thread link (#comment=, Review card) opens its popover only after the
  // scroll settles. Each new request cancels the previous one's wait, as do
  // opening a panel, choosing a highlight, showing an older revision, and
  // unmounting, so a stale request can never replace a newer choice.
  let threadOpenSeq = 0;
  let stopThreadOpenWait: (() => void) | null = null;

  function cancelPendingThreadOpen() {
    threadOpenSeq++;
    stopThreadOpenWait?.();
    stopThreadOpenWait = null;
  }

  function handleCommentDeepLink(commentId: string, allC: Comment[]) {
    cancelPendingThreadOpen();
    const seq = threadOpenSeq;
    const comment = allC.find(c => c.id === commentId);
    // If targeting a reply, resolve to thread root for anchor
    const root = comment?.thread_id
      ? allC.find(c => c.id === comment.thread_id) ?? comment
      : comment;
    if (!root) return;

    // Comments are anchored to the latest text and aren't shown on an older
    // revision: go back to latest, then follow the link once its text and
    // highlights are drawn (one tick renders, the next highlights).
    if (isViewingFixedRevision()) {
      void viewRevision(null);
      tick().then(() => tick()).then(() => {
        if (seq === threadOpenSeq && !isViewingFixedRevision()) handleCommentDeepLink(commentId, get(comments));
      });
      return;
    }

    // No anchor: open the review panel to show the unanchored thread.
    if (!root.anchor?.exact) {
      openReviewPanelForThread(root);
      return;
    }

    const article = contentEl?.querySelector('.prose');
    if (!article) return;

    const definitions = docDefinitions();
    const range = locateAnchor(article, root.anchor, root.anchor_state, definitions);

    if (!range) {
      // Anchor text no longer exists in HEAD — open the review panel so the user
      // can see the orphaned thread entry with its original quote.
      openReviewPanelForThread(root);
      return;
    }

    // This request's own flash marks: a quick earlier request's marks can
    // still be in the document for a moment.
    const flashMarks = scrollToAndHighlight(range);

    // Open the comment popover for the thread
    const threadId = root.thread_id || root.id;
    const thread = allC
      .filter(c => c.thread_id === threadId || c.id === threadId)
      .sort((a, b) => a.created_at.localeCompare(b.created_at));
    if (thread.length > 0) {
      // Position popover after scroll settles
      // Succeeds once: scrollend and the fallback timer can both fire, and a
      // second run would reopen a popover the user already closed.
      const positionPopover = untilDone(() => {
        // Superseded: report done so this request never tries again.
        if (seq !== threadOpenSeq) return true;
        const rootId = root.id;
        const highlight = Array.from(contentEl?.querySelectorAll<HTMLElement>('mark.comment-hl') || [])
          .find(el => el.dataset.commentIds?.split(',').includes(rootId));
        const flash = highlight ? undefined : flashMarks.find(m => m.isConnected);
        const commentMark = highlight ?? flash;
        if (commentMark) {
          closeCommentPopover();
          closeSuggestionPopover();
          alsoOnText = linksAround(commentMark);
          if (highlight) {
            popoverHighlight = trackHighlight(highlight);
            rememberHighlight(highlight);
          } else {
            lastHighlight = null;
            // No comment highlight (e.g. a resolved thread): keep the flash
            // marks past their fade so the popover stays anchored.
            const kept = flashMarks.filter(m => m.isConnected);
            for (const m of kept) m.dataset.keep = '';
            keptAnchorMarks = kept;
            popoverHighlight = root => kept.find(m => m.isConnected && root.contains(m)) ?? null;
          }
          activeThreadRootIds = new Set([threadId]);
          popoverPos = popoverPosFor(commentMark);
          return true;
        }
        return false;
      });
      onceScrolledTo(flashMarks[0], positionPopover);
    }
  }

  /** Call `open` once the smooth scroll that centers `mark` has settled. It
   *  can be called more than once. */
  function onceScrolledTo(mark: HTMLElement | undefined, open: () => unknown) {
    // Wait for scroll to finish before measuring position. scrollend fires
    // on the element that scrolled and doesn't bubble: listen on the
    // document's scroll container.
    const scroller = contentEl?.closest('.content-area');
    if (scroller) {
      // Nothing to wait for when the passage is already where the scroll
      // will put it: open right away instead of after the fallback timer.
      // scrollToAndHighlight centers its first mark, and the smooth scroll
      // hasn't moved yet, so compare against that target directly.
      if (mark) {
        const rect = mark.getBoundingClientRect();
        const view = scroller.getBoundingClientRect();
        const maxTop = scroller.scrollHeight - scroller.clientHeight;
        const target = Math.min(
          maxTop,
          Math.max(0, scroller.scrollTop + (rect.top + rect.height / 2) - (view.top + view.height / 2)),
        );
        if (Math.abs(target - scroller.scrollTop) < 1) open();
      }
    }
    // Open once the scroll settles: on scrollend, or once scroll events
    // stop for a moment (no scrollend support), or after a second if the
    // scroll never starts. A fixed timer alone could fire mid-scroll on a
    // long document, opening the popover while its passage is still off
    // screen, which closes it again at once.
    const target: EventTarget = scroller || document.scrollingElement || document;
    let timer: ReturnType<typeof setTimeout>;
    const stopWaiting = () => {
      clearTimeout(timer);
      target.removeEventListener('scrollend', settle);
      target.removeEventListener('scroll', onScroll);
      if (stopThreadOpenWait === stopWaiting) stopThreadOpenWait = null;
    };
    const settle = () => {
      stopWaiting();
      open();
    };
    const onScroll = () => {
      clearTimeout(timer);
      timer = setTimeout(settle, 150);
    };
    target.addEventListener('scrollend', settle);
    target.addEventListener('scroll', onScroll, { passive: true });
    timer = setTimeout(settle, 1000);
    stopThreadOpenWait = stopWaiting;
  }

  // Plain let — flag only read/written in callbacks; $state not needed.
  let initialAnchorHandled = false;
  // Coming from the editor: where the writer was, held until the reader takes
  // over (see holdSwitchAnchor).
  const switchAnchor = takeModeSwitchAnchor('read');
  let heldAnchor: { anchor: ModeSwitchAnchor; docId: string | null } | null =
    switchAnchor ? { anchor: switchAnchor, docId: get(currentDocId) } : null;

  // The hold only needs to outlast the save that leaving with unsaved text
  // starts: its document lands just after the first render. Any input means
  // the reader is moving on (scrolling, clicking a link or the outline, a
  // key); listening for input rather than watching scrollTop keeps the
  // browser's own scroll adjustments from counting. Failing that, it lets go
  // a few seconds after the first render, once every save has been sent and
  // its result applied (savesSettling). The
  // clock starts at that render, not at mount: loading mermaid for a first
  // diagram can take longer than the hold.
  const HOLD_AFTER_SAVE_MS = 3000;
  // Set while a hold is armed; called once the first render has placed it.
  let holdRendered: (() => void) | null = null;
  $effect(() => {
    if (!heldAnchor) return;
    const events = ['wheel', 'touchstart', 'pointerdown', 'keydown'] as const;
    let timer: ReturnType<typeof setTimeout> | null = null;
    let rendered = false;
    let stopped = false;
    const release = () => { heldAnchor = null; stop(); };
    // Images above the place push it down as they load.
    const onLoad = (e: Event) => {
      if (heldAnchor && e.target instanceof HTMLImageElement) void holdSwitchAnchor(heldAnchor);
    };
    function armTimer() {
      if (timer !== null) { clearTimeout(timer); timer = null; }
      if (rendered && get(savesSettling) === 0) timer = setTimeout(release, HOLD_AFTER_SAVE_MS);
    }
    holdRendered = () => { rendered = true; armTimer(); };
    const unsubscribeSaving = savesSettling.subscribe(armTimer);
    function stop() {
      if (stopped) return;
      stopped = true;
      for (const e of events) window.removeEventListener(e, release, { capture: true });
      contentEl?.removeEventListener('load', onLoad, true);
      unsubscribeSaving();
      if (timer !== null) { clearTimeout(timer); timer = null; }
      holdRendered = null;
    }
    for (const e of events) window.addEventListener(e, release, { capture: true, passive: true });
    // load doesn't bubble; catch it on the way down.
    contentEl?.addEventListener('load', onLoad, true);
    return stop;
  });

  async function holdSwitchAnchor(held: { anchor: ModeSwitchAnchor; docId: string | null }) {
    // Let the suggestion highlights (scheduled above) land first.
    await tick();
    if (heldAnchor !== held) return;
    const scroller = contentEl?.closest<HTMLElement>('.content-area');
    const prose = contentEl?.querySelector('.prose');
    // Measured against the latest render, should another doc have landed meanwhile.
    const shown = get(doc);
    // Another document opened in place: the place belongs to the old one.
    if (!scroller || !prose || !shown || renderFallback || get(currentDocId) !== held.docId) {
      heldAnchor = null;
      return;
    }
    restoreReadAnchor(scroller, prose, shown.content, held.anchor);
  }

  // The text the DOM shows, and which document it is.
  let rendered: { content: string; docId: string | null; images: string } | null = null;

  /** Show the reader's ticks, saved or not, and whether boxes can be clicked. */
  function updateTaskBoxes() {
    const prose = contentEl?.querySelector('.prose');
    if (!prose || !rendered || renderFallback) return;
    syncTaskBoxes(prose, {
      content: rendered.content,
      // A tick not saved yet is in the latest text, not in a revision with the same text.
      shown: isViewingFixedRevision() ? rendered.content : taskToggles.shown(rendered.content),
      blocked: get(doc)?.read_only ? 'Read-only document' : isViewingFixedRevision() ? EDIT_BLOCKED_REASON : null,
    });
  }

  const taskSave = taskToggles.state;
  $effect(() => {
    void $taskSave;
    void viewingFixedRevision;
    updateTaskBoxes();
  });

  function handleTaskChange(e: Event) {
    const box = clickedMarker(e.target);
    if (!box || !rendered) return;
    // The document changed under the tap: show what it says now.
    if (!taskToggles.toggle(rendered.content, box.offset, box.input.checked)) updateTaskBoxes();
  }

  function handleClick(e: MouseEvent) {
    if (contentEl) retargetToNearestBox(e, contentEl);
    handleWorkspaceLinkClick(e);
  }

  let highlightSuggestionsScheduled = false;
  async function scheduleHighlightSuggestions() {
    if (highlightSuggestionsScheduled) return;
    highlightSuggestionsScheduled = true;
    await tick();
    highlightSuggestionsScheduled = false;
    highlightSuggestions();
  }

  $effect(() => {
    return doc.subscribe(async d => {
      if (!d) return;
      const docId = get(currentDocId);
      // Two revisions can have the same text and other images.
      const images = imageParameter();
      const prose = contentEl?.querySelector('.prose');
      // Only ticks changed, usually the reader's own being saved: set the boxes rather
      // than render again, which would flash, redraw diagrams and drop focus.
      if (prose && rendered && !renderFallback && rendered.docId === docId && rendered.images === images
        && sameExceptTicks(rendered.content, d.content, renderedMarkers(prose))) {
        rendered = { content: d.content, docId, images };
        updateTaskBoxes();
        highlightComments();
        void scheduleHighlightSuggestions();
        return;
      }
      const result = renderDocument(d.content, md => String(processor.processSync(md)));
      // extractFrontmatter may not have run (or ran before the overflow); the source shows it.
      if (result.fallback) {
        frontmatter = null;
        // A selection made on the prose would anchor against offsets that no longer apply.
        clearSelection();
      }
      renderedHtml = result.html;
      renderFallback = result.fallback;
      rendered = { content: d.content, docId, images };
      if (contentEl) {
        flashClass = '';
        requestAnimationFrame(() => { flashClass = 'updated-flash'; });
      }
      await tick();
      updateTaskBoxes();
      updateOutline();
      setupHeadingObserver();
      setupTitleObserver();
      highlightComments();
      void scheduleHighlightSuggestions();
      // Coming from the editor, the place is held across renders until the
      // reader takes over: leaving with unsaved text saves it, and the saved
      // document lands just after the first render. Placed before mermaid
      // renders, so the view doesn't sit at the top meanwhile, and again
      // after, since diagrams change heights.
      if (heldAnchor) await holdSwitchAnchor(heldAnchor);
      await renderMermaidBlocks();
      if (heldAnchor) {
        await holdSwitchAnchor(heldAnchor);
        holdRendered?.();
      }

      // Handle URL fragment anchors on initial load
      if (!initialAnchorHandled) {
        initialAnchorHandled = true;
        // Not after a switch from the editor, even once the hold has let go:
        // the reader may have scrolled meanwhile. A real hash change still
        // goes through the hashchange listener.
        if (!switchAnchor) handleFragmentAnchor();
      }
    });
  });

  // Contributors can load after the highlights are drawn; refresh the names.
  $effect(() => contributors.subscribe(() => labelHighlights()));

  $effect(() => {
    return comments.subscribe(async c => {
      anchoredComments = c.filter(x => x.anchor && x.status === 'active' && !x.parent_comment_id);
      await tick();
      highlightComments();
      // Handle deferred comment deep link once comments are available
      if (pendingCommentFragment && c.length > 0) {
        const id = pendingCommentFragment;
        pendingCommentFragment = null;
        // Verify the URL hash still targets this comment
        if (parseCommentFragment(window.location.hash) === id) {
          handleCommentDeepLink(id, c);
        }
      }
    });
  });

  $effect(() => {
    return suggestions.subscribe(async all => {
      await scheduleHighlightSuggestions();
      if (pendingSuggestionFragment && all.length > 0) followSuggestionFragment();
    });
  });

  $effect(() => {
    return showSuggestionHistory.subscribe(() => { void scheduleHighlightSuggestions(); });
  });

  function handleMouseUp(e: MouseEvent) {
    // Ticking a box isn't selecting text; a drag that ends on one still is.
    if (onTaskBox(e.target) && (window.getSelection()?.isCollapsed ?? true)) { clearSelection(); return; }
    // Don't show tooltip if clicking on a comment highlight
    if ((e.target as HTMLElement)?.closest?.('mark.comment-hl')) return;
    // A fresh selection always supersedes any composer open for a previous
    // selection — don't let pending-highlight state leak across selections.
    composerOpen = false;
    selection = buildSelectionState(false);
  }

  /** Whether `box` (viewport px) overlaps the text of any heading in `article`. */
  function coversHeading(article: Element, box: { top: number; bottom: number; left: number; right: number }): boolean {
    for (const h of article.querySelectorAll('h1, h2, h3, h4, h5, h6')) {
      const block = h.getBoundingClientRect();
      if (block.bottom <= box.top || block.top >= box.bottom) continue;
      // The heading element spans the column; only its text counts, not the
      // permalink "#" in the margin.
      const walker = document.createTreeWalker(h, NodeFilter.SHOW_TEXT);
      const range = document.createRange();
      for (let t = walker.nextNode(); t; t = walker.nextNode()) {
        if (t.parentElement?.closest('.heading-anchor')) continue;
        range.selectNodeContents(t);
        for (const r of range.getClientRects()) {
          if (r.width && r.left < box.right && r.right > box.left && r.top < box.bottom && r.bottom > box.top) return true;
        }
      }
    }
    return false;
  }

  function buildSelectionState(positionBelow: boolean): typeof selection {
    if (isViewingFixedRevision()) return null;
    // Every selection in the source fallback maps to the whole document, so an anchor
    // built from it could land on an earlier copy of the same text.
    if (renderFallback) return null;
    const sel = window.getSelection();
    if (!sel || sel.isCollapsed || !sel.toString().trim()) return null;

    const text = sel.toString();
    const range = sel.getRangeAt(0);
    // The empty-document note isn't document text: it has no source position,
    // so an anchor on it would be zero-length (the server rejects it).
    const common = range.commonAncestorContainer;
    const commonEl = common instanceof Element ? common : common.parentElement;
    if (commonEl?.closest('.empty-doc-note, .doc-end-note')) return null;
    const rects = range.getClientRects();
    // getClientRects() returns rects in document order (start→end), regardless of
    // selection direction. Detect backwards selections (focus precedes anchor) so we
    // always pick the rect closest to the actual interaction point.
    const isBackwards = !!(
      sel.anchorNode &&
      sel.focusNode &&
      (sel.anchorNode === sel.focusNode
        ? sel.anchorOffset > sel.focusOffset
        : sel.anchorNode.compareDocumentPosition(sel.focusNode) & Node.DOCUMENT_POSITION_PRECEDING)
    );
    // For mouse (positionBelow=false): anchor near the focus end (where user released).
    // For touch (positionBelow=true): anchor near the anchor end (where user started).
    // In a forward selection these are the last/first rect; swap for backwards selections.
    const useLastRect = positionBelow ? isBackwards : !isBackwards;
    const rect = rects.length
      ? (useLastRect ? rects[rects.length - 1] : rects[0])
      : range.getBoundingClientRect();

    let startOffset = 0;
    let endOffset = 0;
    const startContainer = range.startContainer.parentElement;
    const endContainer = range.endContainer.parentElement;

    if (startContainer) {
      const el = startContainer.closest('[data-source-start]');
      if (el) startOffset = parseInt(el.getAttribute('data-source-start') || '0');
    }
    if (endContainer) {
      const el = endContainer.closest('[data-source-end]');
      if (el) endOffset = parseInt(el.getAttribute('data-source-end') || '0');
    }

    const article = contentEl?.querySelector('.prose');

    // Use the same filtered text index as findTextInDom so that renderedContext
    // and selectionOffset exclude .heading-anchor '#' text nodes. Without this,
    // prefix/suffix captured for disambiguation would contain '#' characters
    // that findTextInDom never sees, breaking anchor resolution near headings.
    const textIdx = article ? buildTextIndex(article) : { textNodes: [], fullText: '' };
    const renderedContext = textIdx.fullText;

    let selectionOffset = 0;
    for (const { node, start } of textIdx.textNodes) {
      if (node === range.startContainer) {
        selectionOffset = start + range.startOffset;
        break;
      }
    }

    // Auto-flip Y position if the preferred direction clips the viewport.
    // COLLAPSED_HEIGHT covers the button bar and governs both the flip decision and the clamp.
    const SELECTION_GAP = 8;    // gap between selection rect and nearest tooltip edge
    const VIEWPORT_MARGIN = 8;  // keep tooltip off the viewport edge
    const COLLAPSED_HEIGHT = 48;
    const spaceAbove = rect.top - VIEWPORT_MARGIN;
    const spaceBelow = window.innerHeight - rect.bottom - VIEWPORT_MARGIN;

    const FLIP_THRESHOLD = COLLAPSED_HEIGHT + SELECTION_GAP;
    let finalPositionBelow = positionBelow;
    if (!positionBelow && spaceAbove < FLIP_THRESHOLD && spaceBelow >= FLIP_THRESHOLD) {
      finalPositionBelow = true;
    } else if (positionBelow && spaceBelow < FLIP_THRESHOLD && spaceAbove >= FLIP_THRESHOLD) {
      finalPositionBelow = false;
    }

    // Mirror the responsive width from CommentTooltip: min(100vw - 32, 300).
    const effectiveTooltipWidth = Math.min(window.innerWidth - 32, 300);
    const x = clampToViewport(rect.left + rect.width / 2, effectiveTooltipWidth);

    // Above a selection on a block's first line, the bar would sit on the heading
    // just before it; go below when that is clear of headings.
    if (!finalPositionBelow && spaceBelow >= FLIP_THRESHOLD && article) {
      const band = (top: number, bottom: number) => ({ top, bottom, left: x - effectiveTooltipWidth / 2, right: x + effectiveTooltipWidth / 2 });
      const above = band(rect.top - SELECTION_GAP - COLLAPSED_HEIGHT, rect.top - SELECTION_GAP);
      const below = band(rect.bottom + SELECTION_GAP, rect.bottom + SELECTION_GAP + COLLAPSED_HEIGHT);
      if (coversHeading(article, above) && !coversHeading(article, below)) finalPositionBelow = true;
    }

    // Clamp using collapsed height to keep the button bar close to the selection.
    // The expanded form may extend further, but the initial anchor stays near the text.
    let y: number;
    if (finalPositionBelow) {
      y = Math.min(rect.bottom + SELECTION_GAP, window.innerHeight - VIEWPORT_MARGIN - COLLAPSED_HEIGHT);
    } else {
      y = Math.max(rect.top - SELECTION_GAP, VIEWPORT_MARGIN + COLLAPSED_HEIGHT);
    }

    const anchorNode = sel.anchorNode;
    const anchorEl = anchorNode
      ? (anchorNode.nodeType === Node.ELEMENT_NODE ? (anchorNode as Element) : anchorNode.parentElement)
      : null;
    const headingEl = anchorEl?.closest?.('h1, h2, h3, h4, h5, h6') ?? null;
    const headingId = (headingEl?.id) || null;

    return {
      x,
      y,
      text,
      start: startOffset,
      end: endOffset,
      renderedContext,
      selectionOffset,
      positionBelow: finalPositionBelow,
      headingId,
      // Clone so the mark survives even if the live selection is later collapsed
      // or moved (e.g. once focus shifts into the composer's textarea).
      range: range.cloneRange(),
    };
  }

  let touchTimer: ReturnType<typeof setTimeout> | null = null;
  const isTouchDevice = window.matchMedia('(pointer: coarse)').matches;
  // Track the last pointer type so selectionchange can skip mouse-driven selections
  let lastPointerType = '';

  function handlePointerDown(e: PointerEvent) {
    lastPointerType = e.pointerType;
  }

  // A collapsed selection doesn't close an open composer (see
  // touchSelectionAction), so a tap outside the tooltip closes it here. Using
  // pointerup rather than pointerdown keeps a pan from counting as a tap: the
  // browser fires pointercancel, not pointerup, once it takes the touch over for
  // scrolling. (A scroll still closes the composer, via the scroll effect below.)
  // Mouse pointers are skipped: a drag that starts in the composer textarea and
  // ends outside the tooltip would otherwise discard the draft, and handleMouseUp
  // already covers fresh mouse selections.
  function handlePointerUp(e: PointerEvent) {
    if (e.pointerType === 'mouse') return;
    if (isTapOutsideComposer(composerOpen, e.target)) clearSelection();
  }

  function handleSelectionChange() {
    if (touchTimer !== null) { clearTimeout(touchTimer); touchTimer = null; }
    touchTimer = setTimeout(() => {
      touchTimer = null;
      const sel = window.getSelection();
      const action = touchSelectionAction({
        hasSelection: !!sel && !sel.isCollapsed && !!sel.toString().trim(),
        composerOpen,
        focusInTooltip: !!document.activeElement?.closest?.('.tooltip'),
      });
      if (action === 'dismiss') clearSelection();
      if (!sel || action !== 'show') return;
      // Mouse selections on coarse-pointer devices are handled by handleMouseUp
      // with positionBelow=false; let that result stand rather than overriding it here
      if (lastPointerType === 'mouse') return;
      if (!contentEl || sel.rangeCount === 0) return;
      const range = sel.getRangeAt(0);
      if (!contentEl.contains(range.commonAncestorContainer)) return;
      // commonAncestorContainer may be a Text node, which has no `closest`; walk up to the element
      const container = range.commonAncestorContainer.nodeType === Node.TEXT_NODE
        ? range.commonAncestorContainer.parentElement
        : (range.commonAncestorContainer as HTMLElement);
      if (container?.closest?.('mark.comment-hl')) return;
      // A fresh selection always supersedes any composer open for a previous
      // selection — don't let pending-highlight state leak across selections.
      composerOpen = false;
      selection = buildSelectionState(true);
    }, 300);
  }

  $effect(() => {
    return () => {
      if (touchTimer !== null) { clearTimeout(touchTimer); touchTimer = null; }
    };
  });

  function handleTouchEnd(e: TouchEvent) {
    // On touch devices, selectionchange handles popup; nothing to do here.
    if (isTouchDevice || onTaskBox(e.target)) return;

    // Non-touch fallback path (devices where primary pointer is not coarse, e.g. hybrid touchscreens)
    // Don't show tooltip if tapping on a comment highlight
    if ((e.target as HTMLElement)?.closest?.('mark.comment-hl')) return;

    // Cancel any pending timer (handles rapid re-taps / double-tap word selection)
    if (touchTimer !== null) { clearTimeout(touchTimer); touchTimer = null; }

    // Delay to let the browser settle the selection after touchend
    touchTimer = setTimeout(() => {
      touchTimer = null;
      // A fresh selection always supersedes any composer open for a previous
      // selection — don't let pending-highlight state leak across selections.
      composerOpen = false;
      selection = buildSelectionState(true);
    }, 50);
  }

  function clearSelection() {
    selection = null;
    composerOpen = false;
  }

  // While the comment/suggest composer is open, give the pending selection an
  // app-owned highlight — the browser's native selection painting is destroyed
  // as soon as focus moves into the composer's textarea.
  $effect(() => {
    if (!composerOpen || !selection) return;
    const range = selection.range;
    // The rendered markdown can be replaced wholesale by a remote edit while
    // the composer is open, detaching the cloned range from the live DOM.
    if (!document.contains(range.commonAncestorContainer)) return;
    let marks: HTMLElement[] = [];
    try {
      marks = wrapRange(range, () => {
        const mark = document.createElement('mark');
        mark.className = 'pending-comment-hl';
        return mark;
      });
    } catch (e) {
      console.warn('[verso] could not highlight pending selection', e);
    }
    return () => {
      for (const mark of marks) {
        const parent = mark.parentNode;
        if (parent) {
          while (mark.firstChild) parent.insertBefore(mark.firstChild, mark);
          parent.removeChild(mark);
          parent.normalize();
        }
      }
    };
  });

  $effect(() => {
    window.addEventListener('hashchange', handleFragmentAnchor);
    return () => {
      window.removeEventListener('hashchange', handleFragmentAnchor);
      cancelPendingThreadOpen();
      stopHeadingTracking?.();
      titleObserver?.disconnect();
      // Neutral until a remounted view seeds the real value; see the store.
      titleHeadingInView.set(true);
    };
  });

  $effect(() => {
    if (!isTouchDevice) return;
    document.addEventListener('selectionchange', handleSelectionChange);
    document.addEventListener('pointerdown', handlePointerDown);
    document.addEventListener('pointerup', handlePointerUp);
    return () => {
      document.removeEventListener('selectionchange', handleSelectionChange);
      document.removeEventListener('pointerdown', handlePointerDown);
      document.removeEventListener('pointerup', handlePointerUp);
    };
  });

  // Close the tooltip on scroll so it doesn't stay pinned at stale viewport coords.
  // Derived boolean ensures the effect only re-runs on null↔non-null transitions, so
  // createdAt is captured once when the tooltip first appears rather than being reset
  // on every selection-object replacement (e.g. user extends the selection).
  // 150ms grace period covers browser auto-scroll-to-selection on iOS Safari.
  // Attach to .content-area (the actual overflow-y:auto scroll container) not window,
  // since scroll events don't bubble past their scroll container.
  const hasSelection = $derived(selection !== null);
  $effect(() => {
    if (!hasSelection) return;
    const createdAt = Date.now();
    const scrollTarget: EventTarget = contentEl?.closest('.content-area') ?? window;
    function handleScroll() {
      if (Date.now() - createdAt < 150) return;
      scrollTarget.removeEventListener('scroll', handleScroll);
      composerOpen = false;
      selection = null;
    }
    scrollTarget.addEventListener('scroll', handleScroll, { passive: true });
    return () => scrollTarget.removeEventListener('scroll', handleScroll);
  });

  // A Review panel card asks to show its thread: scroll to the passage and
  // open the thread popover, as a #comment= link does.
  $effect(() => {
    const id = $openThreadRequest;
    if (!id) return;
    untrack(() => {
      openThreadRequest.set(null);
      handleCommentDeepLink(id, get(comments));
    });
  });

  $effect(() => {
    const suggestion = $scrollToAnchorRequest;
    if (!suggestion) return;
    scrollToAnchorRequest.set(null);
    const article = contentEl?.querySelector('.prose');
    if (!article) return;
    const definitions = docDefinitions();
    const range = locateAnchor(article, suggestion.anchor, suggestion.anchor_state, definitions);
    if (range) scrollToAndHighlight(range);
  });
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<!-- svelte-ignore a11y_click_events_have_key_events -->
<div
  class="document-view {flashClass}"
  bind:this={contentEl}
  use:glideOnChange={[outlinePaneOpen, sidebarOpen, reviewPanelOpen]}
  onmouseup={handleMouseUp}
  ontouchend={handleTouchEnd}
  onclick={handleClick}
  onchange={handleTaskChange}
>
  {#if frontmatter}
    {#if fmExpanded}
      <!-- expanded: div so <pre> text is selectable/copyable -->
      <div class="frontmatter-bar is-expanded">
        <pre class="fm-raw">{frontmatter}</pre>
        <button
          type="button"
          class="fm-toggle"
          aria-label="Collapse frontmatter"
          onclick={() => fmExpanded = false}
        >▲</button>
      </div>
    {:else}
      <!-- collapsed: whole bar is the button for a large hit target -->
      <button
        type="button"
        class="frontmatter-bar"
        aria-expanded={false}
        aria-label="Expand frontmatter"
        onclick={() => fmExpanded = true}
      >
        <span class="fm-preview">{fmOneLine}</span>
        <span class="fm-indicator" aria-hidden="true">▼</span>
      </button>
    {/if}
  {/if}
  {#if renderFallback}
    <p class="render-fallback-note">This document nests lists, quotes or HTML too deeply to display as formatted text, so its source is shown and new comments can’t be added.</p>
  {/if}
  <article class="prose" use:brokenImagePlaceholders>
    {@html renderedHtml}
  </article>
  {#if $doc && !$doc.content.trim()}
    <p class="empty-doc-note">
      {#if $doc.read_only || viewingFixedRevision}This document is empty.{:else}This document is empty. Press Edit to start writing.{/if}
    </p>
  {/if}
  <!-- For someone who opened a shared link and doesn't know verso. Not on
       verso's own seeded pages (read_only), and outside .prose: it is not
       part of the document and can't be anchored to. Shown on an empty
       document too: its own note doesn't say what verso is. -->
  {#if IS_VSO_PUB && $doc && !$doc.read_only}
    <p class="doc-end-note">
      Shared with verso, Markdown with revision history, comments, and suggestions.
      <!-- New tab, so the reader keeps their place in the document. -->
      <a href={landingUrl('doc-end')} target="_blank" rel="noopener">Learn more</a>
    </p>
  {/if}
</div>

{#if selection}
  {#key selection}
    <CommentTooltip
      x={selection.x}
      y={selection.y}
      selectedText={selection.text}
      sourceStart={selection.start}
      sourceEnd={selection.end}
      renderedContext={selection.renderedContext}
      selectionOffset={selection.selectionOffset}
      headingId={selection.headingId}
      onClose={clearSelection}
      readOnly={$doc?.read_only ?? false}
      positionBelow={selection.positionBelow}
      bind:composerOpen
    />
  {/key}
{/if}

{#if activeThread.length > 0 && popoverPos}
  <div class="popover-anchor" style:left="{popoverPos.x}px" style:--popover-width="{popoverPos.width}px" use:keepPopoverInViewport={{ top: popoverPos.y, bottom: popoverPos.bottom }}>
    <!-- Keyed so following an "Also on this text" link to another thread remounts
         the popover instead of carrying over its in-flight state. -->
    {#key [...activeThreadRootIds].sort().join(',')}
      <CommentPopover thread={activeThread} onClose={closeCommentPopover} {alsoOnText} returnFocus={popoverReturnFocus} tabAnchor={popoverTabAnchor} />
    {/key}
  </div>
{/if}

{#if activeSuggestion && suggestionPopoverPos}
  <div class="popover-anchor" style:left="{suggestionPopoverPos.x}px" style:--popover-width="{suggestionPopoverPos.width}px" use:keepPopoverInViewport={{ top: suggestionPopoverPos.y, bottom: suggestionPopoverPos.bottom }}>
    <!-- Keyed by suggestion so each one gets fresh local state (errors, busy flags). -->
    {#key activeSuggestion.id}
      <SuggestionPopover
        suggestion={activeSuggestion}
        onClose={closeSuggestionPopover}
        {alsoOnText}
        returnFocus={popoverReturnFocus}
        tabAnchor={popoverTabAnchor}
        canEdit={!($doc?.read_only ?? false)}
      />
    {/key}
  </div>
{/if}

<style>
  .document-view {
    max-width: var(--content-max-width);
    /* Stays put when a side panel opens (see .content-area in App.svelte);
     * glideOnChange animates the shift when it has to move. */
    margin-left: var(--column-margin-left, auto);
    margin-right: auto;
    padding: 48px 24px 120px;
    position: relative;
  }

  /* --- frontmatter bar --- */

  .frontmatter-bar {
    display: flex;
    align-items: baseline;
    gap: 8px;
    /* Pull bar up to offset the document's 48px top padding — keeps it visually close to the topbar */
    margin: -20px 0 1.5em;
    /* Match .prose's left gutter so the bar aligns with the document text */
    padding-left: 2rem;
    font-family: var(--font-mono);
    font-size: var(--font-size-small);
    color: var(--ink-dim);
  }

  /* Reset button styles when the bar itself is the toggle (collapsed state) */
  button.frontmatter-bar {
    appearance: none;
    background: none;
    border: none;
    text-align: left;
    width: 100%;
    cursor: pointer;
  }

  button.frontmatter-bar:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
    border-radius: 2px;
  }

  .frontmatter-bar.is-expanded {
    align-items: flex-start;
  }

  .fm-preview {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  /* glyph indicator in collapsed bar — no separate interactivity */
  .fm-indicator {
    font-size: 0.6em;
    opacity: 0.4;
    flex-shrink: 0;
    line-height: 2;
  }

  .fm-raw {
    flex: 1;
    margin: 0;
    font-family: var(--font-mono);
    font-size: var(--font-size-small);
    color: var(--ink-dim);
    white-space: pre;
    overflow-x: auto;
  }

  /* collapse button shown only in expanded state */
  .fm-toggle {
    appearance: none;
    background: none;
    border: none;
    padding: 0;
    font-size: 0.6em;
    color: var(--ink-dim);
    opacity: 0.4;
    cursor: pointer;
    flex-shrink: 0;
    line-height: 2;
    transition: opacity 0.1s;
  }

  .fm-toggle:hover {
    opacity: 0.8;
  }

  .fm-toggle:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
    border-radius: 2px;
    opacity: 0.8;
  }

  @media (max-width: 600px) {
    .document-view {
      padding: 24px 16px 80px;
    }
  }

  @media (max-width: 640px) {
    .frontmatter-bar {
      padding-left: 0;
    }
  }

  .prose :global(mark.anchor-hl) {
    background: var(--accent-bg-strong);
    color: inherit;
    border-radius: 2px;
    animation: anchor-fade 2.5s ease-out;
  }

  @keyframes anchor-fade {
    0%, 60% { background: var(--accent-bg-strong); }
    100% { background: transparent; }
  }

  .prose :global(code mark.anchor-hl) {
    background: var(--accent-bg-strong);
  }

  /* What a flash mark becomes when a popover stays anchored to it (see
     scrollToAndHighlight): an invisible anchor, not a highlight. */
  .prose :global(mark.thread-anchor) {
    background: transparent;
    color: inherit;
  }

  .prose :global(mark.comment-hl) {
    background: var(--comment-bg);
    border-bottom: 2px solid var(--comment-border);
    color: inherit;
    cursor: pointer;
    transition: background 0.15s;
    border-radius: 1px;
  }

  .prose :global(mark.comment-hl:hover) {
    background: var(--comment-active-bg);
  }

  /* top is set by keepPopoverInViewport, which also sets --popover-max-height
     and data-capped when the viewport is too short to show the whole popover. */
  .popover-anchor {
    position: fixed;
    /* Above the top bar (100) and the mobile panel overlays (150), below toasts (200).
       Opening a panel closes the popover, so it never sits on top of one. */
    z-index: 160;
  }

  /* Highlights are tab stops, and focus returns to one when its popover closes.
     A mouse click focuses the mark too; only keyboard focus draws the ring. */
  .prose :global(mark[tabindex]:focus) {
    outline: none;
  }

  /* The ring traces each line of a wrapped highlight (outlines follow inline
     line boxes), sits just outside the mark's tint and underline, and the
     tint deepens to its hover shade so the focused one stands out. */
  .prose :global(mark[tabindex]:focus-visible) {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
    border-radius: 2px;
  }

  .prose :global(mark.comment-hl:focus-visible) {
    background: var(--comment-active-bg);
  }

  .prose :global(mark.suggestion-hl:focus-visible) {
    background: var(--suggestion-hl-active-bg);
  }

  .popover-anchor:global([data-capped]) :global(.popover) {
    max-height: var(--popover-max-height);
    overflow-y: auto;
    overscroll-behavior: contain;
  }

  /* Suggestions use a dashed underline and comments a solid one, so the two kinds
     stay distinguishable in grayscale and for colorblind readers, not only by tint.
     The review panel headers repeat both styles as a legend. */
  .prose :global(mark.suggestion-hl) {
    background: var(--suggestion-hl-bg);
    border-bottom: 2px dashed var(--suggestion-hl-border);
    color: inherit;
    cursor: pointer;
    transition: background 0.15s;
    border-radius: 1px;
  }

  .prose :global(mark.suggestion-hl:hover) {
    background: var(--suggestion-hl-active-bg);
  }

  .prose :global(mark.suggestion-hl-accepted),
  .prose :global(mark.suggestion-hl-rejected),
  .prose :global(mark.suggestion-hl-not_applicable) {
    opacity: 0.5;
    text-decoration: line-through;
  }

  /* A mark nested inside `code` would otherwise be painted over by the code span's
     own background, making the highlight invisible on that segment. */
  .prose :global(code mark.comment-hl) {
    background: var(--comment-bg);
  }

  .prose :global(code mark.suggestion-hl) {
    background: var(--suggestion-hl-bg);
  }

  /* A code span the highlight covers whole is wrapped by the mark (see wrapRange);
     let the mark's tint show through so the span reads as one continuous mark. */
  .prose :global(mark.comment-hl code),
  .prose :global(mark.suggestion-hl code),
  .prose :global(mark.pending-comment-hl code),
  .prose :global(mark.anchor-hl code) {
    background: transparent;
  }

  .prose :global(mark.pending-comment-hl) {
    background: var(--accent-bg-strong);
    color: inherit;
    border-radius: 2px;
  }

  .prose :global(code mark.pending-comment-hl) {
    background: var(--accent-bg-strong);
  }

  .doc-end-note {
    /* Not document text: nothing to select, comment on, or suggest over. */
    user-select: none;
    /* The rule and text line up with .prose content. */
    margin: 4em 0 0 2rem;
    padding-top: 1em;
    border-top: var(--border);
    font-family: var(--font-body);
    font-size: var(--font-size-xs);
    line-height: 1.5;
    color: var(--ink-faint);
  }

  .doc-end-note a {
    color: inherit;
    text-decoration: underline;
    text-decoration-color: var(--ink-ghost);
    text-underline-offset: 2px;
  }

  @media (hover: hover) {
    .doc-end-note a:hover {
      color: var(--ink-dim);
    }
  }

  .empty-doc-note {
    /* Not document text: nothing to select, comment on, or suggest over. */
    user-select: none;
    font-size: var(--font-size-small);
    font-style: italic;
    color: var(--ink-faint);
    /* Lines up with .prose content. */
    padding-left: 2rem;
  }

  @media (max-width: 640px) {
    .doc-end-note {
      margin-left: 0;
    }

    .empty-doc-note {
      padding-left: 0;
    }
  }

  .render-fallback-note {
    font-size: var(--font-size-small);
    color: var(--ink-dim);
    /* Lines up with .prose content. */
    padding-left: 2rem;
    margin-bottom: 1.5em;
  }

  .prose :global(pre.source-fallback) {
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
</style>


