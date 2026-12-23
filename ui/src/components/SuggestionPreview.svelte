<script lang="ts">
  // What accepting a suggestion will do, shared by the suggestion popover and the
  // review panel: both sides rendered as prose, then the affected paragraph as it
  // will read afterwards with tracked changes. Nothing is cut short: past a height
  // limit the preview scrolls, and "Show all" lifts the limit.
  import type { Suggestion } from '../lib/types';
  import { currentDocId, doc, selectedRevision } from '../lib/stores';
  import { linkBase } from '../lib/api';
  import { untrack } from 'svelte';
  import { suggestionPreview } from '../lib/suggestionPreview';

  let {
    suggestion,
    maxHeight = '18rem',
  }: {
    suggestion: Suggestion;
    /** Height past which the preview scrolls until "Show all" is pressed. */
    maxHeight?: string;
  } = $props();

  // Accepted or rejected suggestions no longer describe a future change, so they
  // skip the resulting paragraph (and its diff).
  const pending = $derived(suggestion.status === 'pending');
  // Previewed against the client's copy of the document. The server applies the
  // suggestion to its own head, so while a reload is pending after a WS update the
  // paragraph can briefly reflect the previous text.
  const preview = $derived(
    // While an old revision is shown, `$doc.content` is that revision, not the text
    // Accept applies to, so there is no resulting paragraph to show.
    suggestionPreview($doc?.content ?? null, suggestion.anchor, suggestion.replacement, linkBase($currentDocId, $doc), pending && $selectedRevision === null, $doc?.head ?? null),
  );
  const deleteLabel = $derived(preview.whole ? 'Delete this passage' : 'Delete');

  let expanded = $state(false);
  let overflowing = $state(false);
  /** Scrolled to the end: the fade that signals more text comes off. */
  let atEnd = $state(false);
  let el: HTMLElement | null = $state(null);

  /** The collapsed height, taken when "Show all" is pressed. */
  let limit = 0;

  function measure(node: HTMLElement) {
    // Expanded, nothing scrolls: compare with the collapsed height instead, so the
    // toggle goes away if the text shrinks (a WS update) below it.
    overflowing = expanded ? node.scrollHeight > limit + 1 : node.scrollHeight > node.clientHeight + 1;
    if (expanded && !overflowing) expanded = false;
    atEnd = node.scrollTop + node.clientHeight >= node.scrollHeight - 1;
  }

  $effect(() => {
    const node = el;
    // Re-measure when the content changes (new sections, a status change).
    void preview;
    if (!node) return;
    untrack(() => measure(node));
    const ro = new ResizeObserver(() => measure(node));
    ro.observe(node);
    for (const child of node.children) ro.observe(child);
    return () => ro.disconnect();
  });
</script>

<!-- A scroll container must be focusable so keyboard users can scroll it. -->
<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
<div
  class="suggestion-preview"
  class:expanded
  class:overflowing
  class:at-end={atEnd}
  style:--preview-max-height={maxHeight}
  bind:this={el}
  onscroll={() => el && measure(el)}
  tabindex={overflowing && !expanded ? 0 : undefined}
  role={overflowing && !expanded ? 'region' : undefined}
  aria-label={overflowing && !expanded ? 'Suggested edit preview' : undefined}
>
  {#if preview.kind === 'delete'}
    <div class="section">
      <span class="label">{deleteLabel}</span>
      <div class="passage del">{@html preview.currentHtml}</div>
    </div>
  {:else if preview.kind === 'insert'}
    <div class="section">
      <span class="label">Insert</span>
      <div class="passage add">{@html preview.suggestedHtml}</div>
    </div>
  {:else if preview.sameRendering}
    <!-- Only the Markdown differs (a link destination, say): show the source. -->
    <div class="section">
      <span class="label">Current (Markdown)</span>
      <div class="passage del source">{suggestion.anchor.exact}</div>
    </div>
    <div class="section">
      <span class="label">Replace with (Markdown)</span>
      <div class="passage add source">{suggestion.replacement}</div>
    </div>
  {:else}
    <div class="section">
      <span class="label">Current</span>
      <div class="passage del">{@html preview.currentHtml}</div>
    </div>
    <div class="section">
      <span class="label">Replace with</span>
      <div class="passage add">{@html preview.suggestedHtml}</div>
    </div>
  {/if}
  {#if preview.changeHtml !== null}
    <div class="section">
      <span class="label">In this passage</span>
      <div class="passage result">{@html preview.changeHtml}</div>
    </div>
  {/if}
  {#if preview.resultHtml !== null}
    <div class="section">
      <span class="label">After accepting</span>
      <div class="passage result">{@html preview.resultHtml}</div>
    </div>
  {/if}
</div>
{#if overflowing}
  <button
    type="button"
    class="toggle"
    aria-expanded={expanded}
    onclick={() => {
      if (!expanded && el) limit = el.clientHeight;
      expanded = !expanded;
    }}
  >{expanded ? 'Show less' : 'Show all'}</button>
{/if}

<style>
  .suggestion-preview {
    display: flex;
    flex-direction: column;
    gap: 8px;
    max-height: var(--preview-max-height);
    overflow-y: auto;
    overscroll-behavior: contain;
    text-align: left;
  }

  /* Expanded, nothing is left to scroll here, so this must stop being a scroll
     container: with `overflow-y: auto` and `overscroll-behavior: contain` it would
     still take wheel and PageDown input and keep it from reaching the scroller
     around it (the capped suggestion popover's preview section). jsdom doesn't
     do layout or scrolling, so this is checked in a browser only. */
  .suggestion-preview.expanded {
    max-height: none;
    overflow-y: visible;
    overscroll-behavior: auto;
  }

  .suggestion-preview:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  /* More below: fade the bottom edge so the scroll limit reads as one. */
  .suggestion-preview.overflowing:not(.expanded):not(.at-end) {
    mask-image: linear-gradient(to bottom, black calc(100% - 2.5rem), transparent);
  }

  .section {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .label {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
    text-transform: uppercase;
    letter-spacing: 0.04em;
  }

  /* Document serif, at a reading size for a narrow card. */
  .passage {
    font-family: var(--font-body);
    font-size: var(--font-size-small);
    line-height: 1.55;
    color: var(--ink);
    padding: 4px 8px;
    border-radius: 3px;
    /* `start` inherits as a keyword, so each block aligns to its own direction. */
    text-align: start;
    overflow-wrap: anywhere;
  }

  .passage.del {
    color: var(--ink-dim);
    text-decoration: line-through;
    text-decoration-color: var(--diff-del-text);
    border-left: 3px solid var(--suggestion-del-border);
  }

  .passage.add {
    background: var(--suggestion-add-bg);
  }

  .passage.source {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    white-space: pre-wrap;
  }

  .passage.result {
    border-left: 3px solid var(--ink-ghost);
  }

  /* A result that is one tracked block (a whole passage removed) carries the
     block's own border: don't stack the passage's beside it. */
  .passage.result:has(> :global(:is(ins, del).diff-block:only-child)) {
    border-left: none;
    padding-left: 0;
  }

  .passage :global(> :first-child) { margin-top: 0; }
  .passage :global(> :last-child) { margin-bottom: 0; }
  .passage :global(p),
  .passage :global(ul),
  .passage :global(ol),
  .passage :global(blockquote),
  .passage :global(pre),
  .passage :global(table) { margin: 0 0 0.5em; }
  /* Indent each item, not the list, so an item whose direction differs from
     its list's keeps room for its marker (see .prose li). */
  .passage :global(ul),
  .passage :global(ol) { padding: 0; }
  .passage :global(li) { margin-inline-start: 1.4em; }
  .passage :global(ul) { list-style: disc; }
  .passage :global(ol) { list-style: decimal; }
  .passage :global(.preview-heading) {
    font-size: 1.05em;
    font-weight: 600;
    margin: 0 0 0.35em;
    line-height: 1.3;
  }
  .passage :global(blockquote) {
    border-inline-start: 2px solid var(--ink-ghost);
    padding-inline-start: 0.7em;
    color: var(--ink-dim);
    font-style: italic;
  }
  .passage :global(code) {
    font-family: var(--font-mono);
    font-size: 0.88em;
    background: var(--bg-raised);
    padding: 0 0.25em;
    border-radius: 3px;
  }
  .passage :global(pre) {
    background: var(--bg-raised);
    padding: 0.4em 0.6em;
    border-radius: 3px;
    overflow-x: auto;
  }
  .passage :global(pre code) { background: none; padding: 0; }
  .passage :global(img) { max-width: 100%; height: auto; }
  /* Not wrapped in a focusable .table-scroll like document tables: a
     preview is a small excerpt in a review card, and a tab stop per table would
     crowd the card's controls. renderPassage leaves wrapTables out on purpose. */
  .passage :global(table) { border-collapse: collapse; display: block; overflow-x: auto; }
  .passage :global(th),
  .passage :global(td) { border: var(--border); padding: 2px 6px; }
  .passage :global(.preview-link) { color: var(--accent); }
  .passage :global(.preview-image) {
    font-family: var(--font-mono);
    font-size: 0.85em;
    color: var(--ink-dim);
    border: 1px dashed var(--ink-ghost);
    border-radius: 3px;
    padding: 0 0.3em;
  }
  .passage :global(pre.preview-source) {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    white-space: pre-wrap;
    background: none;
    padding: 0;
    margin: 0;
  }

  /* Tracked changes in the resulting paragraph: the Compare view's marks. Deletions
   * are struck, insertions underlined, so neither relies on color alone. */
  .passage :global(ins.diff-ins) {
    text-decoration: underline;
    text-decoration-color: var(--diff-add-border);
    text-decoration-thickness: 1.5px;
    text-underline-offset: 3px;
    background: var(--diff-add-bg);
    border-radius: 2px;
  }
  .passage :global(del.diff-del) {
    text-decoration: line-through;
    text-decoration-color: var(--diff-del-text);
    color: var(--diff-del-text);
    background: var(--diff-del-bg);
    border-radius: 2px;
  }
  .passage :global(ins.diff-after-del),
  .passage :global(del + ins) { margin-inline-start: 0.2em; }
  .passage :global(ins.diff-block),
  .passage :global(del.diff-block) {
    display: block;
    padding-inline-start: 6px;
    border-inline-start: 3px solid;
  }
  .passage :global(ins.diff-block) {
    text-decoration: none;
    border-inline-start-color: var(--diff-add-border);
    background: var(--diff-add-bg);
  }
  .passage :global(ins.diff-block.diff-format) {
    background: none;
    border-inline-start-style: dashed;
    border-inline-start-color: var(--ink-faint);
  }
  .passage :global(ins.diff-format:not(.diff-block)) {
    text-decoration: underline dashed var(--ink-faint);
    text-underline-offset: 3px;
  }
  .passage :global(del.diff-block) {
    border-inline-start-color: var(--diff-del-border);
    color: var(--diff-del-text);
    text-decoration: line-through;
  }
  .passage :global(del.diff-block *) { color: inherit; }

  .toggle {
    align-self: flex-start;
    margin-top: 4px;
    padding: 2px 0;
    border: none;
    background: none;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--accent);
    cursor: pointer;
  }

  .toggle:hover { text-decoration: underline; }

  .toggle:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }

  @media (pointer: coarse) {
    .toggle { min-height: 44px; }
  }
</style>
