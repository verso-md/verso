<script lang="ts">
  import { outlineItems, activeHeadingId, outlinePaneOpen } from '../lib/stores';
  import { scrollIntoViewWithOffset } from '../lib/scroll';
  import { scrollToKeepInView } from '../lib/outlineTracking';
  import { panelFocus } from '../lib/panelFocus';

  let listEl: HTMLDivElement | undefined = $state();

  // Keep the active item in view as the document scrolls through a long
  // outline. Only the list scrolls; scrollIntoView could move the page too.
  $effect(() => {
    const id = $activeHeadingId;
    void $outlineItems;
    if (!listEl || !id) return;
    const item = listEl.querySelector<HTMLElement>(`[data-heading-id="${CSS.escape(id)}"]`);
    if (!item) return;
    const listTop = listEl.getBoundingClientRect().top - listEl.scrollTop;
    const rect = item.getBoundingClientRect();
    const top = scrollToKeepInView(rect.top - listTop, rect.bottom - listTop, listEl.scrollTop, listEl.clientHeight);
    if (top !== null) listEl.scrollTo({ top });
  });

  function scrollToHeading(id: string) {
    const el = document.getElementById(id);
    if (el) scrollIntoViewWithOffset(el);
    history.replaceState(null, '', '#' + encodeURIComponent(id));
    // Close drawer on mobile after navigation. Focus moves to the heading
    // first, so it lands where the reader went, not back on the toolbar.
    if (window.matchMedia('(max-width: 600px)').matches) {
      if (el instanceof HTMLElement) {
        if (!el.hasAttribute('tabindex')) el.tabIndex = -1;
        el.focus({ preventScroll: true });
      }
      outlinePaneOpen.set(false);
    }
  }
</script>

<aside class="outline-pane" aria-label="Outline" use:panelFocus={{ name: 'outline', close: () => outlinePaneOpen.set(false) }}>
  <div class="outline-list" bind:this={listEl}>
    {#each $outlineItems as item}
      {#if item.type === 'break'}
        <hr class="outline-divider" />
      {:else if item.type === 'first-line'}
        <button
          class="outline-item first-line"
          onclick={() => scrollToHeading(item.id)}
        >
          {item.text}
        </button>
      {:else if item.type === 'heading'}
        <button
          class="outline-item"
          class:h1={item.level === 1}
          class:h2={item.level === 2}
          class:h3={item.level === 3}
          class:h4={item.level === 4}
          class:active={item.id === $activeHeadingId}
          aria-current={item.id === $activeHeadingId ? 'location' : undefined}
          data-heading-id={item.id}
          onclick={() => scrollToHeading(item.id)}
        >
          {item.text}
        </button>
      {/if}
    {/each}
    {#if $outlineItems.length === 0}
      <div class="outline-empty">No headings</div>
    {/if}
  </div>
</aside>

<style>
  .outline-pane {
    width: var(--outline-width);
    flex-shrink: 0;
    border-right: var(--border);
    background: var(--bg);
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  .outline-list {
    flex: 1;
    overflow-y: auto;
    padding: 12px 0 6px;
  }

  .outline-item {
    display: block;
    width: 100%;
    text-align: left;
    padding: 4px 16px;
    border: none;
    background: none;
    cursor: pointer;
    font-family: var(--font-sans);
    font-size: var(--font-size-small);
    color: var(--ink-dim);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    line-height: 1.5;
    transition: background 0.1s, color 0.1s;
  }

  .outline-item:hover {
    background: var(--accent-bg);
    color: var(--accent);
  }

  /* Inset so the scrolling list doesn't clip the ring's left and right
     edges on these full-width rows. */
  .outline-item:focus-visible {
    outline-offset: -2px;
  }

  .outline-item.active {
    color: var(--accent);
    font-weight: 600;
  }

  /* h1 — document title, visually distinct */
  .outline-item.h1 {
    color: var(--ink);
    font-weight: 600;
    font-size: var(--font-size-small);
    margin-bottom: 2px;
  }

  /* h2 — top-level sections, flush */
  .outline-item.h2 {
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
  }

  /* h3 — sub-sections, indented */
  .outline-item.h3 {
    padding-left: 28px;
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
  }

  /* h4 — sub-sub-sections, more indented */
  .outline-item.h4 {
    padding-left: 40px;
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
  }

  .outline-item.h2:hover,
  .outline-item.h3:hover,
  .outline-item.h4:hover {
    color: var(--accent);
  }

  /* first-line — inferred from section content, not an authored landmark */
  .outline-item.first-line {
    color: var(--ink-faint);
    font-size: var(--font-size-xs);
    font-style: italic;
  }

  .outline-divider {
    border: none;
    border-top: var(--border);
    margin: 6px 16px;
  }

  .outline-empty {
    padding: 12px 16px;
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
    font-family: var(--font-mono);
  }

  @media (max-width: 600px) {
    .outline-pane {
      position: fixed;
      top: var(--topbar-height);
      left: 0;
      bottom: 0;
      width: min(280px, 80vw);
      z-index: 150;
      box-shadow: 4px 0 24px rgba(0, 0, 0, 0.15);
      animation: slide-in 0.2s ease-out;
    }

    @keyframes slide-in {
      from { transform: translateX(-100%); }
      to { transform: translateX(0); }
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .outline-pane {
      animation: none;
    }
  }
</style>
