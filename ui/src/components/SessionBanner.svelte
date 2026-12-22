<script lang="ts">
  import { signedOutOf } from '../lib/stores';
</script>

<!-- Goes away by itself: once the browser has a session again, the page's
     WebSocket reconnects. -->
{#if $signedOutOf}
  <div class="session-banner" role="alert">
    {#if $signedOutOf === 'daemon'}
      This page is disconnected from verso. Run <code>verso open</code> in a terminal to reconnect.
    {:else}
      This page is disconnected from verso. Restart <code>verso serve --auth</code> and open the link it prints.
    {/if}
  </div>
{/if}

<style>
  .session-banner {
    padding: 8px 16px;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink);
    background: var(--accent-bg);
    border-bottom: var(--border);
    flex-shrink: 0;
  }

  .session-banner code {
    font-family: var(--font-mono);
    font-size: inherit;
    padding: 1px 5px;
    border-radius: 3px;
    background: color-mix(in srgb, var(--ink) 8%, transparent);
  }
</style>
