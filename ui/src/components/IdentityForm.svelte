<script lang="ts">
  import { get } from 'svelte/store';
  import { contributorIdentity } from '../lib/stores';
  import type { ContributorIdentity } from '../lib/stores';

  // One title everywhere the form appears (comment, suggest, reply, save).
  const HEADING = 'Who are you?';

  let {
    onSave,
    onCancel,
    submitLabel = 'Continue',
    cancelLabel = 'Cancel',
    autofocus = true,
  }: {
    onSave: (identity: ContributorIdentity) => void;
    onCancel: () => void;
    submitLabel?: string;
    cancelLabel?: string;
    /** Off when the form appears on its own, so it doesn't interrupt typing elsewhere. */
    autofocus?: boolean;
  } = $props();

  // Prefilled when changing an identity entered earlier.
  const previous = get(contributorIdentity);
  let name = $state(previous?.name ?? '');
  let email = $state(previous?.email ?? '');
  let error = $state('');
  let nameInputEl: HTMLInputElement | undefined = $state();

  // Take focus on open, matching the comment composer. Besides being the next
  // thing the user does, it keeps the form "active" for touch handlers.
  $effect(() => {
    // preventScroll: a programmatic scroll of the content area would trip
    // DocumentView's close-on-scroll handler.
    if (autofocus) nameInputEl?.focus({ preventScroll: true });
  });

  function submit() {
    error = '';
    const trimmedName = name.trim();
    const trimmedEmail = email.trim();
    if (!trimmedName) { error = 'Name is required.'; return; }
    if (!trimmedEmail || trimmedEmail.indexOf('@') <= 0) {
      error = 'A valid email is required.'; return;
    }
    const identity: ContributorIdentity = { name: trimmedName, email: trimmedEmail };
    contributorIdentity.set(identity);
    onSave(identity);
  }

  function handleKeydown(e: KeyboardEvent) {
    if (e.key === 'Enter') submit();
    if (e.key === 'Escape') {
      // Mark it handled so a containing popover's own Escape handler
      // (CommentPopover) leaves itself open.
      e.preventDefault();
      onCancel();
    }
  }
</script>

<div class="identity-heading">{HEADING}</div>
<div class="identity-hint">Your name and email are recorded with what you write.</div>
<input
  class="identity-input"
  placeholder="Name"
  aria-label="Name"
  autocomplete="name"
  bind:value={name}
  bind:this={nameInputEl}
  onkeydown={handleKeydown}
/>
<input
  class="identity-input"
  type="email"
  placeholder="Email"
  aria-label="Email"
  autocomplete="email"
  bind:value={email}
  onkeydown={handleKeydown}
/>
{#if error}
  <div class="identity-error">{error}</div>
{/if}
<div class="identity-actions">
  <button class="identity-cancel" onclick={onCancel}>{cancelLabel}</button>
  <button class="identity-submit" onclick={submit}>{submitLabel}</button>
</div>

<style>
  .identity-heading {
    font-size: var(--font-size-small);
    font-weight: 600;
    color: var(--ink);
    margin-bottom: 8px;
  }

  .identity-hint {
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    margin: -4px 0 8px;
  }

  .identity-input {
    width: 100%;
    border: var(--border-strong);
    border-radius: 4px;
    padding: 7px 10px;
    font-family: var(--font-body);
    font-size: var(--font-size-small);
    color: var(--ink);
    background: var(--bg);
    margin-bottom: 6px;
    box-sizing: border-box;
    display: block;
  }

  .identity-input::placeholder {
    color: var(--ink-ghost);
  }

  .identity-input:focus {
    outline: 2px solid var(--accent);
    outline-offset: -1px;
  }

  .identity-error {
    font-size: var(--font-size-xs);
    color: var(--diff-del-text, #c0392b);
    margin-bottom: 6px;
  }

  .identity-actions {
    display: flex;
    justify-content: flex-end;
    gap: 6px;
    margin-top: 2px;
  }

  .identity-cancel {
    padding: 4px 10px;
    border: var(--border);
    border-radius: 4px;
    background: none;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    cursor: pointer;
  }

  .identity-submit {
    padding: 4px 14px;
    border: none;
    border-radius: 4px;
    background: var(--accent);
    color: var(--bg);
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    cursor: pointer;
  }

  @media (hover: hover) {
    .identity-submit:hover:not(:disabled) {
      background: var(--accent-hover);
    }
  }

  @media (pointer: coarse) {
    .identity-cancel,
    .identity-submit {
      min-height: 44px;
      padding: 0 14px;
    }
  }
</style>
