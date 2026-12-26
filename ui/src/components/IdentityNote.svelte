<script lang="ts">
  import type { EffectiveIdentity } from '../lib/stores';

  let {
    identity,
    verb,
    onChange,
  }: {
    identity: EffectiveIdentity;
    /** Leading words, e.g. "Commenting as". */
    verb: string;
    /** Called when the user asks to change an identity they entered. */
    onChange?: () => void;
  } = $props();

  // A hosted page has only the identity entered in the browser.
  const isHosted = !!window.__VERSO_API__;
  const hintId = $props.id();
  let showHint = $state(false);
</script>

{#if isHosted}
  <div class="identity-note">
    <span class="identity-note-text one-line" title={identity.email}>{verb} <strong>{identity.name}</strong></span>
    {#if onChange}
      <button type="button" class="identity-change" onclick={onChange}>change</button>
    {/if}
  </div>
{:else}
  <div class="identity-note">
    <span class="identity-note-text wrapping">
      {verb} <strong><bdi>{identity.name.trim() || identity.email}</bdi></strong>
      {#if identity.name.trim()}<bdi>&lt;{identity.email}&gt;</bdi>{/if}
      from {identity.configured ? identity.source : 'this browser'}
    </span>
    {#if identity.configured}
      <button
        type="button"
        class="identity-change"
        aria-expanded={showHint}
        aria-controls={hintId}
        onclick={() => { showHint = !showHint; }}
      >change</button>
    {:else if onChange}
      <button type="button" class="identity-change" onclick={onChange}>change</button>
    {/if}
  </div>
  {#if identity.configured}
    <p class="identity-hint" id={hintId} hidden={!showHint}>{identity.howToChange}</p>
  {/if}
{/if}

<style>
  .identity-note {
    display: flex;
    align-items: baseline;
    gap: 6px;
    min-width: 0;
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
  }

  .wrapping {
    min-width: 0;
    overflow-wrap: anywhere;
    line-height: 1.5;
  }

  .one-line {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .identity-note-text strong {
    font-weight: 600;
    color: var(--ink);
  }

  .identity-hint {
    margin: 4px 0 0;
    font-size: var(--font-size-xs);
    line-height: 1.5;
    color: var(--ink-dim);
    overflow-wrap: anywhere;
  }

  .identity-change {
    flex-shrink: 0;
    padding: 0;
    border: none;
    background: none;
    font: inherit;
    color: var(--accent);
    cursor: pointer;
    text-decoration: underline;
    text-underline-offset: 2px;
  }

  @media (pointer: coarse) {
    .identity-change {
      min-height: 44px;
      padding: 0 6px;
    }
  }
</style>
