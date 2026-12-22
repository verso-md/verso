<script lang="ts">
  import { get } from 'svelte/store';
  import { doc, diffRevisions, diffPickCount, sidebarOpen, reviewPanelOpen, currentDocId } from '../lib/stores';
  import { glideOnChange } from '../lib/columnGlide';
  import { getRevision, linkBase } from '../lib/api';
  import { closedDetails, collectChanges, hasLeftChange, stepChange } from '../lib/changeNav';
  import { lineDiff } from '../lib/diff';
  import { scrollBehavior } from '../lib/scroll';
  import { nestingTooDeep, renderProseDiff } from '../lib/proseDiff';
  import { handleWorkspaceLinkClick } from '../lib/workspaceLinks';
  import { brokenImagePlaceholders } from '../lib/brokenImages';

  let leftId = $state('');
  let rightId = $state('');
  let contents = $state<{ left: string; right: string } | null>(null);
  let loading = $state(false);
  let error = $state('');
  let mode = $state<'prose' | 'source'>('prose');

  // Lists or blockquotes nested too deep for a prose diff: the source diff is shown instead.
  const tooDeep = $derived(!!contents && (nestingTooDeep(contents.left) || nestingTooDeep(contents.right)));
  const showSource = $derived(mode === 'source' || tooDeep);
  // $derived is lazy: each view's diff is only computed once that view is shown.
  const prose = $derived.by(() => {
    if (!contents || tooDeep) return null;
    try {
      return renderProseDiff(contents.left, contents.right, linkBase($currentDocId, $doc));
    } catch (e) {
      return { error: String(e) };
    }
  });
  const sourceLines = $derived(contents ? lineDiff(contents.left, contents.right) : []);

  // --- stepping between changes ---

  let toolbar = $state<HTMLElement | null>(null);
  let proseEl = $state<HTMLElement | null>(null);
  let sourceEl = $state<HTMLElement | null>(null);
  let changes = $state.raw<Element[][]>([]);
  let current = $state<number | null>(null);
  let toolbarHeight = $state(0);
  // Where the last step scrolled to, and whether scrolling has stopped since (see hasLeftChange).
  let steppedTo = 0;
  let settled = false;
  let scrollFrame = 0;

  // A string, so a re-render that produces the same diff keeps the current change.
  const proseHtml = $derived(prose && 'html' in prose ? prose.html : '');

  $effect(() => {
    // The diff's content, so a different one is collected again.
    if (showSource) void sourceLines;
    else void proseHtml;
    const root = showSource ? sourceEl : proseEl;
    changes = root ? collectChanges(root) : [];
    current = null;
  });

  $effect(() => {
    const container = toolbar?.closest<HTMLElement>('.content-area');
    if (!container) return;
    const settle = () => { settled = true; };
    if ('onscrollend' in window) {
      container.addEventListener('scrollend', settle);
      return () => container.removeEventListener('scrollend', settle);
    }
    let timer: ReturnType<typeof setTimeout> | undefined;
    const debounce = () => {
      clearTimeout(timer);
      timer = setTimeout(settle, 150);
    };
    container.addEventListener('scroll', debounce);
    return () => {
      clearTimeout(timer);
      container.removeEventListener('scroll', debounce);
    };
  });

  // Scroll padding reaches over the sticky toolbar, so focusing a button there would
  // scroll the page. The diff's content has a scroll margin instead (see .prose-diff).
  $effect(() => {
    const container = toolbar?.closest<HTMLElement>('.content-area');
    if (!container) return;
    container.style.scrollPaddingTop = '0px';
    return () => { container.style.scrollPaddingTop = ''; };
  });

  $effect(() => {
    const marked = current === null ? [] : changes[current] ?? [];
    marked.forEach(el => el.classList.add('diff-current'));
    return () => marked.forEach(el => el.classList.remove('diff-current'));
  });

  function goToChange(dir: 1 | -1) {
    const container = toolbar?.closest('.content-area');
    if (!toolbar || !container || !changes.length) return;
    const area = container.getBoundingClientRect();
    // The sticky toolbar covers the top of the scroll area.
    const top = area.top + toolbar.offsetHeight;
    // Inside a closed <details> nothing is laid out, so measure the <details> itself.
    const rect = (el: Element) => (closedDetails(el).at(-1) ?? el).getBoundingClientRect();
    const extent = (change: Element[]) => ({
      top: rect(change[0]).top,
      bottom: rect(change[change.length - 1]).bottom,
    });

    const left = current !== null && hasLeftChange(
      { settled, top: container.scrollTop, steppedTo },
      extent(changes[current]),
      { top, bottom: area.bottom },
    );
    const next = stepChange(changes.length, i => extent(changes[i]).top - top, left ? null : current, dir);
    current = next;

    const change = changes[next];
    for (const el of change) closedDetails(el).forEach(details => { details.open = true; });
    // The end first, so that the start wins when both don't fit.
    revealSideways(change[change.length - 1], container);
    revealSideways(change[0], container);
    // Leave some of the text before the change in view.
    const context = toolbar.offsetHeight + (area.height - toolbar.offsetHeight) * 0.2;
    const target = container.scrollTop + extent(change).top - area.top - context;
    steppedTo = Math.max(0, Math.min(target, container.scrollHeight - container.clientHeight));
    settled = false;
    // Once per frame: Chrome can drop a smooth scroll begun in the same frame as another,
    // which would leave the page away from the current change.
    cancelAnimationFrame(scrollFrame);
    scrollFrame = requestAnimationFrame(() => {
      settled = false;
      container.scrollTo({ top: steppedTo, behavior: scrollBehavior() });
    });
  }

  /** Scroll wide tables and code blocks around `el` so that it shows. */
  function revealSideways(el: Element, container: Element) {
    for (let box = el.parentElement; box && box !== container; box = box.parentElement) {
      if (box.scrollWidth <= box.clientWidth || !/auto|scroll/.test(getComputedStyle(box).overflowX)) continue;
      const at = el.getBoundingClientRect();
      const view = box.getBoundingClientRect();
      if (at.left < view.left || at.right > view.right) {
        box.scrollLeft += at.left - view.left - box.clientWidth * 0.2;
      }
    }
  }

  function handleKeydown(e: KeyboardEvent) {
    const target = e.target instanceof Element ? e.target : null;
    if (target?.closest('input:not([type="checkbox"]), textarea, [contenteditable]:not([contenteditable="false"])')) return;
    if (e.key !== ']' && e.key !== '[') return;
    // Cmd+[ is the browser's Back. Ctrl+Alt is AltGr, which types [ on some layouts.
    if (e.metaKey || (e.ctrlKey && !e.altKey)) return;
    if (!changes.length) return;
    e.preventDefault();
    goToChange(e.key === ']' ? 1 : -1);
  }

  $effect(() => {
    return diffRevisions.subscribe(async dr => {
      if (!dr) {
        leftId = '';
        rightId = '';
        contents = null;
        loading = false;
        error = '';
        return;
      }

      const [l, r] = dr;
      leftId = l;
      rightId = r;
      loading = true;
      error = '';

      const docId = get(currentDocId);
      // A newer selection, or another document, may arrive while this fetch is in flight.
      const isCurrent = () => leftId === l && rightId === r && get(currentDocId) === docId;
      try {
        const [left, right] = await Promise.all([getRevision(l, docId), getRevision(r, docId)]);
        if (isCurrent()) {
          contents = { left: left.content, right: right.content };
        }
      } catch (e) {
        if (isCurrent()) {
          error = `Failed to load revisions: ${e}`;
          contents = null;
        }
      } finally {
        if (isCurrent()) {
          loading = false;
        }
      }
    });
  });
</script>

<svelte:window onkeydown={handleKeydown} />

<div class="diff-view" class:source={showSource} style:--diff-toolbar-height="{toolbarHeight}px" use:glideOnChange={[sidebarOpen, reviewPanelOpen]}>
  {#if !leftId || !rightId}
    <div class="diff-empty">
      <!-- Mirrors the sidebar's hint for the current step. -->
      {#if !$sidebarOpen}
        <p>Open history and pick two revisions to compare.</p>
      {:else if $diffPickCount === 1}
        <p>Pick the second revision in the sidebar (older is &ldquo;from&rdquo;).</p>
      {:else}
        <p>Pick the first revision in the sidebar.</p>
      {/if}
    </div>
  {:else if loading}
    <div class="diff-loading">Loading diff...</div>
  {:else if error}
    <div class="diff-error">{error}</div>
  {:else}
    <div class="diff-toolbar" bind:this={toolbar} bind:offsetHeight={toolbarHeight}>
      <div class="diff-revs">
        <span class="diff-rev removed" title="Older revision {leftId}"><del>{leftId.slice(0, 8)}</del></span>
        <span class="diff-rev-arrow" aria-hidden="true">→</span>
        <span class="diff-rev added" title="Newer revision {rightId}"><ins>{rightId.slice(0, 8)}</ins></span>
      </div>
      <div class="diff-nav">
        <span class="diff-count" role="status">
          {#if !showSource && prose && 'error' in prose}
            <!-- The error is shown below; nothing is known about the changes. -->
          {:else if changes.length === 0}
            {showSource ? 'no changes' : 'no text changes'}
          {:else}
            {current === null ? '' : `${current + 1} of `}{changes.length} change{changes.length === 1 ? '' : 's'}
          {/if}
        </span>
        {#if changes.length > 0}
          <button type="button" onclick={() => goToChange(-1)} title="Previous change ([)" aria-label="Previous change" aria-keyshortcuts="[">
            <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true"><polyline points="4,10 8,6 12,10"/></svg>
          </button>
          <button type="button" onclick={() => goToChange(1)} title="Next change (])" aria-label="Next change" aria-keyshortcuts="]">
            <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true"><polyline points="4,6 8,10 12,6"/></svg>
          </button>
        {/if}
      </div>
      <div class="diff-mode" role="group" aria-label="Diff view">
        <button type="button" aria-pressed={!showSource} disabled={tooDeep} onclick={() => (mode = 'prose')}>Prose</button>
        <button type="button" aria-pressed={showSource} onclick={() => (mode = 'source')}>Source</button>
      </div>
    </div>

    {#if !showSource}
      {#if prose && 'error' in prose}
        <div class="diff-error">Couldn't render the prose diff: {prose.error}</div>
      {:else if prose}
        {#if prose.frontmatterChanged}
          <p class="diff-note">Frontmatter changed. Switch to Source to see it.</p>
        {/if}
        <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
        <article class="prose prose-diff" bind:this={proseEl} onclick={handleWorkspaceLinkClick} use:brokenImagePlaceholders>
          {@html prose.html}
        </article>
      {/if}
    {:else}
      {#if mode === 'prose'}
        <p class="diff-note">Lists or quotes here nest too deeply to show as prose, so this is the source diff.</p>
      {/if}
      <pre class="diff-content" bind:this={sourceEl}>{#each sourceLines as line}<span class={line.type}>{#if line.segments}{line.text[0]}{#each line.segments as seg}{#if seg.type === 'equal'}{seg.text}{:else if seg.type === 'delete'}<del>{seg.text}</del>{:else}<ins>{seg.text}</ins>{/if}{/each}{:else}{line.text}{/if}
</span>{/each}</pre>
    {/if}
  {/if}
</div>

<style>
  /* Same column position as DocumentView, so entering or leaving Compare (or opening
   * a side panel) doesn't move the text. See --column-margin-left in App.svelte. */
  .diff-view {
    max-width: var(--content-max-width);
    margin-left: var(--column-margin-left, auto);
    margin-right: auto;
    padding: 32px 24px 120px;
  }

  /* The wider source view centers in the space left by the panels. */
  .diff-view.source {
    max-width: var(--diff-max-width);
    margin-left: auto;
  }

  .diff-empty, .diff-loading {
    text-align: center;
    color: var(--ink-dim);
    padding: 48px 0;
  }

  .diff-error {
    color: var(--diff-del-text);
    padding: 16px;
  }

  /* Stays in reach while stepping through a long diff. */
  .diff-toolbar {
    position: sticky;
    top: 0;
    z-index: 5; /* above document text, some of which has a z-index; as in RevisionStrip */
    padding-block: 8px;
    background: var(--bg);
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 8px 16px;
    margin-bottom: 20px;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
  }

  /* Line the toolbar up with the reading column's text (.prose has a 2rem gutter). */
  .diff-view:not(.source) .diff-toolbar {
    padding-left: 2rem;
  }

  .diff-view.source .diff-toolbar {
    margin-bottom: 4px;
  }

  .diff-revs {
    display: flex;
    align-items: baseline;
    gap: 8px;
  }

  .diff-rev del,
  .diff-rev ins {
    text-decoration-thickness: 1px;
  }

  .diff-rev.removed {
    color: var(--diff-del-text);
  }

  .diff-rev.added {
    color: var(--diff-add-text);
  }

  .diff-rev.added ins {
    text-decoration: underline;
    text-underline-offset: 3px;
  }

  .diff-nav {
    display: flex;
    align-items: center;
    gap: 2px;
    margin-left: auto;
  }

  .diff-count {
    margin-right: 6px;
    font-variant-numeric: tabular-nums;
  }

  .diff-nav button {
    display: inline-flex;
    padding: 4px;
    border: none;
    border-radius: 4px;
    background: transparent;
    color: var(--ink-dim);
    cursor: pointer;
  }

  .diff-nav button:hover {
    background: var(--bg-raised);
    color: var(--ink);
  }

  .diff-nav button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }

  .diff-nav svg {
    width: 16px;
    height: 16px;
  }

  .diff-mode {
    display: inline-flex;
    border: var(--border-strong);
    border-radius: 4px;
    overflow: hidden;
  }

  .diff-mode button {
    font: inherit;
    padding: 3px 10px;
    border: none;
    background: transparent;
    color: var(--ink-dim);
    cursor: pointer;
  }

  .diff-mode button + button {
    border-left: var(--border-strong);
  }

  .diff-mode button[aria-pressed='true'] {
    background: var(--bg-raised);
    color: var(--ink);
  }

  .diff-mode button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }

  .diff-note {
    font-size: var(--font-size-small);
    color: var(--ink-dim);
    padding-left: 2rem;
    margin-bottom: 1.5em;
  }

  @media (max-width: 640px) {
    .diff-view {
      padding: 24px 16px 80px;
    }

    .diff-view:not(.source) .diff-toolbar {
      padding-left: 0;
    }

    .diff-note {
      padding-left: 0;
    }
  }

  /* The change last stepped to. */
  .diff-view :global(.diff-current) {
    outline: 1.5px solid var(--accent);
    outline-offset: 1px;
  }

  /* Source lines fill .diff-content, which clips anything outside it. */
  .diff-content :global(.diff-current) {
    outline-offset: -1.5px;
  }

  /* --- prose view markers --- */

  /* Links followed or focused stop below the sticky toolbar. */
  .prose-diff :global(*) {
    scroll-margin-top: calc(var(--diff-toolbar-height) + 8px);
  }

  .prose-diff :global(ins.diff-ins) {
    text-decoration: underline;
    text-decoration-color: var(--diff-add-border);
    text-decoration-thickness: 1.5px;
    text-underline-offset: 3px;
    background: var(--diff-add-bg);
    border-radius: 2px;
  }

  .prose-diff :global(del.diff-del) {
    text-decoration: line-through;
    text-decoration-color: var(--diff-del-text);
    text-decoration-thickness: 1px;
    color: var(--diff-del-text);
    background: var(--diff-del-bg);
    border-radius: 2px;
  }

  /* Strikethrough doesn't apply to images: a removed image is faded, desaturated and
   * framed with a dashed outline; an added one gets a solid outline. */
  .prose-diff :global(del.diff-del img),
  .prose-diff :global(del.diff-block img),
  .prose-diff :global(ins.diff-ins img),
  .prose-diff :global(ins.diff-block:not(.diff-format) img) {
    margin: 4px;
  }

  .prose-diff :global(del.diff-del img),
  .prose-diff :global(del.diff-block img) {
    opacity: 0.45;
    filter: grayscale(0.6);
    outline: 2px dashed var(--diff-del-text);
    outline-offset: 2px;
  }

  .prose-diff :global(ins.diff-ins img),
  .prose-diff :global(ins.diff-block:not(.diff-format) img) {
    outline: 2px solid var(--diff-add-text);
    outline-offset: 2px;
  }

  /* A replacement reads as "old new", not "oldnew", also when the new words sit
   * inside a link or emphasis (diff-after-del is set across element boundaries). */
  .prose-diff :global(ins.diff-after-del),
  .diff-content del + ins {
    margin-inline-start: 0.2em;
  }

  .prose-diff :global(ins.diff-block),
  .prose-diff :global(del.diff-block) {
    display: block;
    margin-inline-start: -14px;
    padding-inline-start: 11px;
    border-inline-start: 3px solid;
  }

  /* The rule hangs into .prose's left gutter; there is none on the right, so an
   * RTL block keeps its rule inside the column. */
  .prose-diff :global(ins.diff-block[dir="rtl"]),
  .prose-diff :global(del.diff-block[dir="rtl"]) {
    margin-inline-start: 0;
  }

  /* Whole added blocks: tinted with a rule; whole removed blocks add strikethrough,
   * so the two differ without relying on color. */
  .prose-diff :global(ins.diff-block) {
    text-decoration: none;
    border-inline-start-color: var(--diff-add-border);
    background: var(--diff-add-bg);
  }

  /* Same words, different Markdown: a dashed rule, no tint. */
  .prose-diff :global(ins.diff-block.diff-format) {
    background: none;
    border-inline-start-style: dashed;
    border-inline-start-color: var(--ink-faint);
  }

  /* Formatting-only change inside a list item or table row. */
  .prose-diff :global(ins.diff-format:not(.diff-block)) {
    text-decoration: underline dashed var(--ink-faint);
    text-decoration-thickness: 1px;
    text-underline-offset: 3px;
  }

  .prose-diff :global(del.diff-block) {
    border-inline-start-color: var(--diff-del-border);
    color: var(--diff-del-text);
    text-decoration: line-through;
    text-decoration-color: var(--diff-del-text);
  }

  .prose-diff :global(del.diff-block *) {
    color: inherit;
  }

  @media (max-width: 640px) {
    .prose-diff :global(ins.diff-block),
    .prose-diff :global(del.diff-block) {
      margin-inline-start: 0;
    }
  }

  /* --- source view --- */

  .diff-content {
    border-radius: 4px;
    margin: 0;
    font-size: var(--font-size-small);
    line-height: 1.6;
    white-space: pre-wrap;
    overflow-wrap: break-word;
    overflow-x: hidden;
  }

  .diff-content :global(.added),
  .diff-content :global(.removed),
  .diff-content :global(.context) {
    display: block;
    padding-left: calc(12px + 1ch);
    padding-right: 12px;
    text-indent: -1ch;
  }

  .diff-content :global(.added) {
    background: var(--diff-add-bg);
    color: var(--diff-add-text);
    border-left: 3px solid var(--diff-add-border);
  }

  .diff-content :global(.removed) {
    background: var(--diff-del-bg);
    color: var(--diff-del-text);
    border-left: 3px solid var(--diff-del-border);
  }

  .diff-content :global(.context) {
    border-left: 3px solid transparent;
  }

  .diff-content ins,
  .diff-content del {
    border-radius: 2px;
  }

  .diff-content ins {
    text-decoration: underline;
    text-underline-offset: 3px;
    background: var(--diff-add-bg);
    font-weight: 600;
  }

  .diff-content del {
    text-decoration: line-through;
    background: var(--diff-del-bg);
    font-weight: 600;
  }

  .diff-content :global(.separator) {
    display: block;
    padding: 4px 12px;
    color: var(--ink-faint);
    font-style: italic;
    text-align: center;
    background: var(--bg-sunken);
  }
</style>
