<script lang="ts">
  import { tick, untrack } from 'svelte';
  import { get } from 'svelte/store';
  import type { Suggestion } from '../lib/types';
  import { acceptSuggestion, rejectSuggestion } from '../lib/api';
  import { detachedAnchor, focusDropped, watchLeave, patchIfUnreplaced, refusalPatch, suggestionActionErrorMessage, undoErrorMessage, type ResolvedStatus } from '../lib/suggestionState';
  import { noteAnnotationAction } from '../lib/annotationAction';
  import { suggestions, contributors, effectiveIdentity, currentDocId } from '../lib/stores';
  import { contributorLabel as labelFor } from '../lib/contributor';
  import AuthorName from './AuthorName.svelte';
  import { formatAge } from '../lib/revisionList';
  import type { AlsoOnTextLink } from '../lib/nestedHighlights';
  import AlsoOnText from './AlsoOnText.svelte';
  import Popover from './Popover.svelte';
  import SuggestionPreview from './SuggestionPreview.svelte';

  let {
    suggestion,
    onClose,
    canEdit = true,
    alsoOnText = [],
    returnFocus,
    tabAnchor,
  }: {
    suggestion: Suggestion;
    onClose: () => void;
    canEdit?: boolean;
    alsoOnText?: AlsoOnTextLink[];
    returnFocus?: () => HTMLElement | null;
    tabAnchor?: () => HTMLElement | null;
  } = $props();

  let accepting = $state(false);
  let rejecting = $state(false);
  let undoing = $state(false);
  let error = $state('');

  // `suggestion` is a snapshot taken when the popover opened, not a view of
  // the store, so a status the server reports in a refusal (409 "already
  // accepted") is kept here too. Keyed by id so it can't leak onto another
  // suggestion if the popover is reused.
  let refused = $state<{ id: string; status: ResolvedStatus } | null>(null);
  const status = $derived(refused?.id === suggestion.id ? refused.status : suggestion.status);

  // Anchor state from the store's current record, which WS events and
  // refetches replace when re-anchoring changes it; the snapshot otherwise.
  const detached = $derived(detachedAnchor($suggestions.find(s => s.id === suggestion.id) ?? suggestion));
  const canUndo = $derived(
    canEdit &&
    status === 'rejected' &&
    !!$effectiveIdentity?.email &&
    !!suggestion.contributor_email &&
    suggestion.contributor_email.toLowerCase() === $effectiveIdentity.email.toLowerCase()
  );

  const suggestionAuthor = $derived(
    labelFor(suggestion.contributor, $contributors, suggestion.contributor_name),
  );

  // Accept/Reject/Undo close the popover when they finish. If the user followed
  // an "Also on this text" link meanwhile, this popover is gone and onClose
  // would close the one that replaced it.
  // While the popover is capped, the preview section scrolls on its own (below):
  // then it must be a tab stop, so keyboard users can scroll it.
  let diffEl: HTMLElement | null = $state(null);
  let diffScrolls = $state(false);
  $effect(() => {
    const node = diffEl;
    if (!node) return;
    const measure = () => { diffScrolls = node.scrollHeight > node.clientHeight + 1; };
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(node);
    for (const child of node.children) ro.observe(child);
    return () => ro.disconnect();
  });

  let mounted = true;
  $effect(() => () => { mounted = false; });

  // When the button that had focus disappears, focus goes back to the same
  // button if it is still offered, else to the error after a failed action,
  // else to the note saying why Accept is gone. Focus elsewhere (the reader
  // clicked into the document) is left alone.
  let actionsEl: HTMLElement | null = $state(null);
  let errorEl: HTMLElement | null = $state(null);
  let noteEl: HTMLElement | null = $state(null);
  /** The class of the action button that has focus, if any. */
  function focusedButton(): string | null {
    const a = document.activeElement;
    if (!(a instanceof HTMLButtonElement) || !actionsEl?.contains(a)) return null;
    return a.classList.contains('btn-accept') ? '.btn-accept' : a.classList.contains('btn-reject') ? '.btn-reject' : null;
  }
  async function keepFocus(button: string | null) {
    if (!button) return;
    await tick();
    if (!mounted || !focusDropped()) return;
    // Only the pending action row's buttons: Undo shares the Accept styling.
    const restored = status === 'pending' ? actionsEl?.querySelector<HTMLElement>(button) : null;
    (restored ?? errorEl ?? noteEl)?.focus();
  }

  // Re-anchoring can make the suggestion stale or orphaned while the popover
  // is open, removing Accept. `$effect.pre` runs before the DOM update, while
  // Accept is still there to ask about.
  let wasDetached = untrack(() => detached);
  $effect.pre(() => {
    if (detached && !wasDetached && focusedButton() === '.btn-accept') keepFocus('.btn-accept');
    wasDetached = detached;
  });

  /** Show the status a refused accept or reject names (see `refused`), and
   *  write what it says to `requestRecord`, the store's record when the
   *  request was sent, unless a WS event or refetch has replaced it since.
   *  `detached` reads anchor_state from the store, so a stale/orphaned
   *  refusal hides Accept. */
  function noteRefusal(e: unknown, requestRecord: Suggestion | undefined) {
    const patch = refusalPatch(e);
    if (patch.status && patch.status !== 'pending') refused = { id: suggestion.id, status: patch.status };
    suggestions.update(all => patchIfUnreplaced(all, requestRecord, patch));
  }

  const storeRecord = () => get(suggestions).find(s => s.id === suggestion.id);

  async function handleAccept() {
    if (accepting || rejecting || undoing) return;
    // Before `accepting` disables the button, which can drop its focus.
    const button = focusedButton();
    // The reader pressing or focusing outside the popover meanwhile cancels
    // putting focus back.
    const leave = button ? watchLeave(() => actionsEl?.closest('[role="dialog"]')) : null;
    accepting = true;
    error = '';
    const docId = $currentDocId;
    const moved = () => get(currentDocId) !== docId;
    const requestRecord = storeRecord();
    try {
      const updated = await acceptSuggestion(suggestion.id, docId, $effectiveIdentity ?? undefined);
      // The reader moved to another document: this result is the old one's.
      if (moved()) return;
      suggestions.update(all => all.map(s => s.id === updated.id ? updated : s));
      noteAnnotationAction([updated.id]);
      if (mounted) onClose();
    } catch (e) {
      if (moved()) return;
      error = suggestionActionErrorMessage(e, 'Failed to accept suggestion.');
      noteRefusal(e, requestRecord);
      console.error(e);
    } finally {
      accepting = false;
      leave?.stop();
    }
    if (error) keepFocus(leave?.left() ? null : button);
  }

  async function handleReject() {
    if (accepting || rejecting || undoing) return;
    // Before `rejecting` disables the button, which can drop its focus.
    const button = focusedButton();
    // The reader pressing or focusing outside the popover meanwhile cancels
    // putting focus back.
    const leave = button ? watchLeave(() => actionsEl?.closest('[role="dialog"]')) : null;
    rejecting = true;
    error = '';
    const docId = $currentDocId;
    const moved = () => get(currentDocId) !== docId;
    const requestRecord = storeRecord();
    try {
      const updated = await rejectSuggestion(suggestion.id, docId, $effectiveIdentity ?? undefined);
      // The reader moved to another document: this result is the old one's.
      if (moved()) return;
      suggestions.update(all => all.map(s => s.id === updated.id ? updated : s));
      noteAnnotationAction([updated.id]);
      if (mounted) onClose();
    } catch (e) {
      if (moved()) return;
      error = suggestionActionErrorMessage(e, 'Failed to reject suggestion.');
      noteRefusal(e, requestRecord);
      console.error(e);
    } finally {
      rejecting = false;
      leave?.stop();
    }
    if (error) keepFocus(leave?.left() ? null : button);
  }

  async function handleUndo() {
    if (accepting || rejecting || undoing) return;
    undoing = true;
    error = '';
    const docId = $currentDocId;
    const moved = () => get(currentDocId) !== docId;
    try {
      const updated = await acceptSuggestion(suggestion.id, docId, $effectiveIdentity ?? undefined);
      // The reader moved to another document: this result is the old one's.
      if (moved()) return;
      suggestions.update(all => all.map(s => s.id === updated.id ? updated : s));
      noteAnnotationAction([updated.id]);
      if (mounted) onClose();
    } catch (e) {
      if (moved()) return;
      error = undoErrorMessage(e);
      console.error(e);
    } finally {
      undoing = false;
    }
  }
</script>

{#snippet title()}Suggested edit{/snippet}

<Popover label="Suggested edit" {onClose} {returnFocus} {tabAnchor} {title}>
  <!-- A scroll container must be focusable so keyboard users can scroll it. -->
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
  <div
    class="diff"
    bind:this={diffEl}
    tabindex={diffScrolls ? 0 : undefined}
    role={diffScrolls ? 'region' : undefined}
    aria-label={diffScrolls ? 'Suggested edit preview' : undefined}
  >
    <div class="meta">
      <span class="author" title={suggestionAuthor.title}><AuthorName author={suggestionAuthor} /></span>
      <span class="time">{formatAge(suggestion.created_at)}</span>
    </div>
    <SuggestionPreview {suggestion} maxHeight="min(45vh, 22rem)" />
  </div>

  {#if error}
    <div class="error" role="alert" tabindex="-1" bind:this={errorEl}>{error}</div>
  {/if}

  {#if canEdit && status === 'pending'}
    <div class="popover-actions" bind:this={actionsEl}>
      <!-- Always rendered, so a change while the popover is open is announced. -->
      <!-- Empty while the error says the same thing, so it isn't announced
           twice; a different error (a failed request) doesn't hide it. -->
      <span class="detached-note" role="status" aria-atomic="true" tabindex="-1" bind:this={noteEl}>{detached && error !== detached ? detached : ''}</span>
      <button
        class="btn-reject"
        disabled={accepting || rejecting}
        onclick={handleReject}
      >{rejecting ? 'Rejecting…' : 'Reject'}</button>
      {#if !detached}
        <button
          class="btn-accept"
          disabled={accepting || rejecting}
          onclick={handleAccept}
        >{accepting ? 'Accepting…' : 'Accept'}</button>
      {/if}
    </div>
  {:else if canUndo}
    <div class="popover-actions">
      <div class="status-badge-inline status-{status}">{status}</div>
      <button
        class="btn-accept"
        disabled={undoing}
        onclick={handleUndo}
      >{undoing ? 'Undoing…' : 'Undo'}</button>
    </div>
  {:else if status !== 'pending'}
    <div class="status-badge status-{status}">{status}</div>
  {/if}

  <AlsoOnText links={alsoOnText} />
</Popover>

<style>
  /* Same as a comment's author line in CommentPopover. */
  .meta {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .author {
    font-size: var(--font-size-small);
    font-weight: 600;
    color: var(--ink);
  }

  .time {
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
  }

  .diff {
    padding: 10px 14px;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  /* When DocumentView caps the popover's height (a long suggestion, expanded),
     Popover lays its sections out in a column: the preview takes what the
     header and actions leave and scrolls, so Accept and Reject stay in view.
     The minimum keeps some preview showing; below it the popover scrolls.
     Its contents don't shrink, so this section is the one scroller: the
     viewport code saves and restores the scroll offsets of the popover's
     direct children only. */
  :global(.popover-anchor[data-capped]) .diff {
    flex: 1 1 auto;
    min-height: 96px;
    overflow-y: auto;
    overscroll-behavior: contain;
  }

  :global(.popover-anchor[data-capped]) .diff > :global(*) {
    flex-shrink: 0;
  }

  /* "Show less" stays at hand at the bottom of the scroller. It also keeps the
     scroller from jumping to the end when "Show all" is pressed: the viewport
     code scrolls the focused toggle into view once the cap changes. */
  :global(.popover-anchor[data-capped]) .diff :global(.toggle) {
    position: sticky;
    bottom: -10px;
    margin-bottom: -10px;
    align-self: stretch;
    padding: 4px 0 6px;
    text-align: left;
    background: var(--bg-raised);
  }

  .diff:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }

  :global(.popover-anchor[data-capped]) .error,
  :global(.popover-anchor[data-capped]) .popover-actions,
  :global(.popover-anchor[data-capped]) .status-badge {
    flex-shrink: 0;
  }

  .error {
    padding: 6px 14px;
    font-size: var(--font-size-xs);
    color: var(--diff-del-text);
  }

  .popover-actions {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: 6px;
    padding: 8px 14px;
    border-top: var(--border);
  }

  /* Focused when a refusal removes the button that had focus; same ring as
     buttons (app.css). */
  .error:focus-visible,
  .detached-note:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
    border-radius: 2px;
  }

  /* Full-width inside the popover's clipped box: draw the ring inside. */
  .error:focus-visible {
    outline-offset: -2px;
  }

  .detached-note {
    margin-right: auto;
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
  }

  .btn-reject {
    padding: 4px 12px;
    border: var(--border-strong);
    border-radius: 4px;
    background: none;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    cursor: pointer;
  }

  .btn-reject:hover:not(:disabled) {
    background: var(--bg-sunken);
  }

  .btn-accept {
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
    .btn-accept:hover:not(:disabled) {
      background: var(--accent-hover);
    }
  }

  @media (pointer: coarse) {
    .btn-accept,
    .btn-reject {
      min-height: 44px;
      padding: 0 16px;
    }
  }

  .btn-accept:disabled,
  .btn-reject:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .status-badge {
    padding: 6px 14px;
    font-size: var(--font-size-xs);
    font-family: var(--font-mono);
    color: var(--ink-faint);
    border-top: var(--border);
    text-transform: uppercase;
    letter-spacing: 0.04em;
  }

  .status-badge-inline {
    font-size: var(--font-size-xs);
    font-family: var(--font-mono);
    color: var(--ink-faint);
    text-transform: uppercase;
    letter-spacing: 0.04em;
  }
</style>
