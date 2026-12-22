<script lang="ts">
  /** Links from a highlight's popover to the highlights enclosing it. */
  import type { AlsoOnTextLink } from '../lib/nestedHighlights';

  let { links }: { links: AlsoOnTextLink[] } = $props();
</script>

{#if links.length > 0}
  <div class="also-on-text">
    <span class="also-label">Also on this text:</span>
    {#each links as link, i (i)}
      <button type="button" class="also-link" onclick={link.open}>{link.label}</button>
    {/each}
  </div>
{/if}

<style>
  .also-on-text {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 4px 8px;
    flex-shrink: 0;
    padding: 8px 14px;
    border-top: var(--border);
    font-size: 12px;
    color: var(--ink-faint);
  }

  .also-link {
    background: none;
    border: none;
    /* A larger hit area for touch without shifting the row's layout. */
    padding: 6px 2px;
    margin: -6px -2px;
    font: inherit;
    color: var(--accent);
    cursor: pointer;
    text-decoration: underline;
    text-underline-offset: 2px;
  }

  .also-link:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
    border-radius: 2px;
  }
</style>
