<script lang="ts">
  import { toasts } from '../lib/stores';
  import AgentIcon from './AgentIcon.svelte';
</script>

{#if $toasts.length > 0}
  <div class="toast-stack" role="status" aria-live="polite">
    {#each $toasts as toast (toast.id)}
      <div class="toast">
        {#if toast.agent}<AgentIcon />{/if}{toast.message}
        {#if toast.action}
          {@const action = toast.action}
          <span class="toast-sep" aria-hidden="true">·</span>
          <button
            class="toast-action"
            onclick={() => {
              toasts.update(list => list.filter(t => t.id !== toast.id));
              action.run();
            }}
          >{action.label}</button>
        {/if}
      </div>
    {/each}
  </div>
{/if}

<style>
  .toast-stack {
    position: fixed;
    bottom: 16px;
    right: 16px;
    z-index: 200;
    display: flex;
    flex-direction: column;
    gap: 8px;
    pointer-events: none;
  }

  .toast {
    background: var(--bg-raised);
    color: var(--ink);
    border: var(--border-strong);
    border-radius: 4px;
    padding: 8px 12px;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    box-shadow: 0 4px 16px rgba(0, 0, 0, 0.12);
    max-width: 320px;
  }

  .toast-sep {
    color: var(--ink-faint);
    margin: 0 4px;
  }

  .toast-action {
    pointer-events: auto;
    background: none;
    border: none;
    padding: 0;
    color: var(--accent);
    font: inherit;
    text-decoration: underline;
    cursor: pointer;
  }

  @media (max-width: 600px) {
    .toast-stack {
      left: 16px;
      right: 16px;
      bottom: 16px;
    }
    .toast {
      max-width: none;
    }
  }
</style>
