<script lang="ts">
  import { tick } from 'svelte';
  import { forgetDocument, relocateDocument, setDocumentArchived, setDocumentPinned, setSyncPaused, type DaemonDocument } from '../lib/daemonApi';

  // What can be done with a document in the daemon's list. The list itself
  // follows through `daemonEvents`.
  let { d, showSync, onLeave }: {
    d: DaemonDocument;
    /** Whether the server syncs documents. */
    showSync: boolean;
    /** The document is about to leave the list on view. */
    onLeave: () => void;
  } = $props();

  let busy = $state(false);
  let error = $state('');
  let asking = $state<'forget' | 'relocate' | null>(null);
  let newPath = $state('');

  const isGone = $derived(d.state === 'MISSING');
  const isSynced = $derived(showSync && !isGone && !d.archived);

  // The buttons aren't `disabled` meanwhile: that would drop the focus.
  async function run(action: () => Promise<void>, leaves = false) {
    if (busy) return;
    busy = true;
    error = '';
    try {
      await action();
      asking = null;
      if (leaves) onLeave();
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    } finally {
      busy = false;
    }
  }

  let root: HTMLElement | null = $state(null);
  let opener = '';

  async function ask(what: 'forget' | 'relocate') {
    opener = `.ask-${what}`;
    error = '';
    if (what === 'relocate') newPath = d.displayPath;
    asking = what;
    await tick();
    root?.querySelector<HTMLElement>(what === 'relocate' ? 'input' : '.cancel')?.focus();
  }

  async function cancel() {
    asking = null;
    error = '';
    await tick();
    root?.querySelector<HTMLElement>(opener)?.focus();
  }

  function submitPath(e: SubmitEvent) {
    e.preventDefault();
    const path = newPath.trim();
    if (path) run(() => relocateDocument(d.id, path), true);
  }
</script>

<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<div
  class="controls"
  role="group"
  aria-label="Controls for {d.title}"
  bind:this={root}
  onkeydown={e => { if (asking && e.key === 'Escape') cancel(); }}
>
  {#if asking === 'relocate'}
    <form onsubmit={submitPath}>
      <label for="path-{d.id}">New path of the .md file</label>
      <input id="path-{d.id}" type="text" bind:value={newPath} spellcheck="false" autocomplete="off" autocapitalize="off" />
      <button type="submit" aria-disabled={busy} disabled={!newPath.trim()}>Relocate</button>
      <button type="button" class="cancel" onclick={cancel}>Cancel</button>
    </form>
  {:else if asking === 'forget'}
    <span class="question">Remove from this list? The file and its history stay on disk.</span>
    <button type="button" class="danger" aria-disabled={busy} onclick={() => run(() => forgetDocument(d.id), true)}>Forget</button>
    <button type="button" class="cancel" onclick={cancel}>Cancel</button>
  {:else}
    {#if isGone}
      <button type="button" class="ask-relocate" onclick={() => ask('relocate')}>Relocate…</button>
    {/if}
    {#if isSynced && !d.pinnedByConfig && (d.remoteUrl || d.pinned)}
      <button type="button" aria-disabled={busy} title="Keep it synced as soon as either side changes, however long ago you used it"
        onclick={() => run(() => setDocumentPinned(d.id, !d.pinned))}>{d.pinned ? 'Unpin' : 'Pin'}</button>
    {/if}
    {#if isSynced && (d.remoteUrl || d.excluded)}
      <button type="button" aria-disabled={busy} onclick={() => run(() => setSyncPaused(d.id, !d.excluded))}>{d.excluded ? 'Resume sync' : 'Pause sync'}</button>
    {/if}
    <button type="button" aria-disabled={busy} title={d.archived ? undefined : 'Hide it from this list and from search, and stop syncing it'}
      onclick={() => run(() => setDocumentArchived(d.id, !d.archived), true)}>{d.archived ? 'Unarchive' : 'Archive'}</button>
    <button type="button" class="ask-forget" onclick={() => ask('forget')}>Forget…</button>
    {#if isSynced && d.pinnedByConfig}
      <span class="note">To unpin it, take it out of [daemon] pinned in verso's config.toml.{d.pinned ? ' It is pinned here too, so then click Unpin here.' : ''}</span>
    {/if}
  {/if}
  {#if error}
    <p class="error" role="alert">{error}</p>
  {/if}
</div>

<style>
  .controls,
  form {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px 8px;
  }

  .controls {
    padding: 0 12px 10px;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
  }

  form {
    flex: 1;
  }

  label,
  .question,
  .note,
  .error {
    flex-basis: 100%;
  }

  input {
    flex: 1;
    min-width: 0;
    padding: 5px 8px;
    border: var(--border-strong);
    border-radius: 4px;
    background: var(--bg);
    color: var(--ink);
    font: inherit;
  }

  button {
    padding: 4px 10px;
    border: var(--border-strong);
    border-radius: 4px;
    background: none;
    color: var(--ink-dim);
    font: inherit;
    cursor: pointer;
  }

  button:disabled,
  button[aria-disabled='true'] {
    color: var(--ink-faint);
    cursor: default;
  }

  .danger {
    color: var(--diff-del-text);
  }

  @media (hover: hover) {
    button:hover:not(:disabled) {
      background: var(--bg-raised);
    }

    button:hover:not(:disabled, .danger) {
      color: var(--ink);
    }
  }

  button:focus-visible,
  input:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }

  .error {
    margin: 0;
    color: var(--diff-del-text);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  @media (pointer: coarse) {
    button,
    input {
      min-height: 44px;
    }
  }
</style>
