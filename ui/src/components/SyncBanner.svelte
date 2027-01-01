<script lang="ts">
  import { syncStatus, syncErrorDismissed } from '../lib/stores';

  let dismissed = $derived($syncErrorDismissed);
  let status = $derived($syncStatus);

  // When sync recovers (state leaves 'error'), clear the dismissed marker so a
  // fresh error with the same message in a later cycle is shown again.
  $effect(() => {
    if (status && status.state !== 'error' && $syncErrorDismissed !== null) {
      syncErrorDismissed.set(null);
    }
  });

  let visible = $derived.by(() => {
    if (!status) return null;
    if (!status.enabled) return status.error ? ('stopped' as const) : null;
    if (status.state === 'conflict') return 'conflict' as const;
    if (status.state === 'error' && status.error && status.error !== dismissed) return 'error' as const;
    return null;
  });
</script>

{#if visible === 'conflict'}
  <div class="sync-banner conflict" role="alert">
    <span class="banner-icon" aria-hidden="true">✕</span>
    <span class="banner-text">
      Merge conflict{status?.error ? `: ${status.error}` : ''}
    </span>
  </div>
{:else if visible === 'stopped' && status}
  <div class="sync-banner error" role="status">
    <span class="banner-icon" aria-hidden="true">!</span>
    <span class="banner-text">Not syncing: {status.error}</span>
  </div>
{:else if visible === 'error' && status}
  <div class="sync-banner error" role="alert">
    <span class="banner-icon" aria-hidden="true">!</span>
    <span class="banner-text">Sync error: {status.error}</span>
    <button
      class="banner-dismiss"
      type="button"
      aria-label="Dismiss"
      onclick={() => syncErrorDismissed.set(status?.error ?? null)}
    >×</button>
  </div>
{/if}

<style>
  .sync-banner {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 8px 16px;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    border-bottom: var(--border);
    flex-shrink: 0;
  }

  .sync-banner.conflict {
    background: var(--status-disconnected-bg, rgba(220, 60, 60, 0.08));
    color: var(--status-disconnected, #c23);
    border-bottom-color: var(--status-disconnected, #c23);
  }

  .sync-banner.error {
    background: var(--accent-bg);
    color: var(--ink);
  }

  .banner-icon {
    font-weight: 700;
    font-size: 12px;
    width: 14px;
    text-align: center;
    flex-shrink: 0;
  }

  .banner-text {
    flex: 1;
    min-width: 0;
    word-break: break-word;
  }

  .banner-dismiss {
    background: none;
    border: none;
    font-size: 16px;
    line-height: 1;
    color: inherit;
    cursor: pointer;
    padding: 2px 6px;
    opacity: 0.7;
  }

  .banner-dismiss:hover {
    opacity: 1;
  }

  .banner-dismiss:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }
</style>
