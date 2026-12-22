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
</script>

<div class="identity-note">
  <span
    class="identity-note-text"
    title={identity.configured ? `${identity.email}, from this document's config.toml` : identity.email}
  >{verb} <strong>{identity.name}</strong></span>
  {#if !identity.configured && onChange}
    <button type="button" class="identity-change" onclick={onChange}>change</button>
  {/if}
</div>

<style>
  .identity-note {
    display: flex;
    align-items: baseline;
    gap: 6px;
    min-width: 0;
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
  }

  .identity-note-text {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .identity-note-text strong {
    font-weight: 600;
    color: var(--ink);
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
