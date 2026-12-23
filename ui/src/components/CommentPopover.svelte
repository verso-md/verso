<script lang="ts" module>
  // Unsent replies, keyed by thread root, so closing the popover (Escape,
  // outside click, close button) doesn't throw a draft away. In-memory only.
  const replyDrafts = new Map<string, string>();
</script>

<script lang="ts">
  import { get } from 'svelte/store';
  import { tick, untrack } from 'svelte';
  import type { Comment } from '../lib/types';
  import { postComment } from '../lib/api';
  import { addressOfLatest } from '../lib/revisionAddress';
  import { submitFailureText } from '../lib/draftSubmit';
  import { comments, contributors, effectiveIdentity, currentDocId } from '../lib/stores';
  import { commentAuthorLabel } from '../lib/contributor';
  import AuthorName from './AuthorName.svelte';
  import { formatAge } from '../lib/revisionList';
  import { POPOVER_RESIZED } from '../lib/popoverPosition';
  import { resolveFailureMessage, resolveThread } from '../lib/resolve';
  import { noteAnnotationAction } from '../lib/annotationAction';
  import IdentityForm from './IdentityForm.svelte';
  import IdentityNote from './IdentityNote.svelte';
  import AlsoOnText from './AlsoOnText.svelte';
  import Popover from './Popover.svelte';
  import type { AlsoOnTextLink } from '../lib/nestedHighlights';

  let {
    thread,
    onClose,
    alsoOnText = [],
    returnFocus,
    tabAnchor,
  }: {
    thread: Comment[];
    onClose: () => void;
    alsoOnText?: AlsoOnTextLink[];
    returnFocus?: () => HTMLElement | null;
    tabAnchor?: () => HTMLElement | null;
  } = $props();
  let draftKey = $derived((thread.find(c => c.id === c.thread_id) ?? thread[0])?.id ?? '');
  let replyText = $state(untrack(() => replyDrafts.get(draftKey) ?? ''));
  // Restore the draft if the popover is reused for another thread...
  $effect.pre(() => {
    const key = draftKey;
    untrack(() => { replyText = replyDrafts.get(key) ?? ''; });
  });
  // ...and keep the current thread's draft up to date.
  $effect(() => {
    const key = draftKey;
    if (!key) return;
    if (replyText.trim()) replyDrafts.set(key, replyText);
    else replyDrafts.delete(key);
  });
  let submitting = $state(false);
  let linkCopied = $state(false);
  let showIdentityForm = $state(false);
  // Whether the identity form was opened by sending a reply (send it once
  // the identity is entered) or by "change" (just go back to the draft).
  let replyAfterIdentity = false;
  let resolving = $state(false);
  // The roots being resolved, captured at click time. resolveThread marks
  // them resolved optimistically, which empties openRoots at once; this
  // keeps the button (and its busy label) mounted until the requests settle.
  let resolvingRoots = $state<Comment[]>([]);
  let resolveError = $state('');
  let replyError = $state('');
  let resetTimeout: ReturnType<typeof setTimeout> | undefined;

  let threadEl = $state<HTMLElement | null>(null);
  // `wasAtBottom` / `justSubmitted` are intentionally not `$state`:
  // they are read only inside `$effect` and must not trigger re-renders.
  // An existing thread opens scrolled to its newest reply, next to the
  // composer; replies that arrive later follow the bottom only if the reader
  // is still there. The open scroll waits a tick and a frame after the
  // thread first renders, so any height cap is in; a reply landing in that
  // window doesn't auto-scroll on its own.
  let wasAtBottom = false;
  let measuredOpen = false;
  let justSubmitted = false; // one-shot flag; set immediately before store update, consumed by next $effect run
  // Whether entries are cut off above / below the visible part of the
  // thread; each fades that edge out as a cue that there's more to scroll.
  let moreAbove = $state(false);
  let moreBelow = $state(false);
  let threadScrolls = $derived(moreAbove || moreBelow);

  const SCROLL_THRESHOLD = 16;

  function measureScroll(el: HTMLElement) {
    wasAtBottom = el.scrollTop + el.clientHeight >= el.scrollHeight - SCROLL_THRESHOLD;
    moreAbove = el.scrollTop > 1;
    moreBelow = el.scrollTop + el.clientHeight < el.scrollHeight - 1;
  }

  function handleThreadScroll(e: Event) {
    measureScroll(e.currentTarget as HTMLElement);
  }

  // Auto-scroll when thread entries change (not when the element first mounts).
  $effect(() => {
    if (!thread.length) return; // reads thread, establishes reactivity; no-op on empty
    const el = threadEl;
    if (!el) return;

    if (!measuredOpen) {
      measuredOpen = true;
      // After the frame keepPopoverInViewport may cap the height in. A
      // thread short enough not to scroll counts as at the bottom, so the
      // first reply that makes it overflow is still brought into view.
      tick().then(() => requestAnimationFrame(() => {
        if (!el.isConnected) return;
        el.scrollTop = el.scrollHeight;
        measureScroll(el);
      }));
      return;
    }

    const shouldScroll = wasAtBottom || justSubmitted;
    justSubmitted = false;

    // Measured either way: a reply landing below a reader who scrolled up
    // adds entries past the bottom edge, which should fade in.
    let cancelled = false;
    tick().then(() => {
      if (cancelled || !el.isConnected) return;
      if (shouldScroll) el.scrollTop = el.scrollHeight;
      measureScroll(el);
    });
    return () => { cancelled = true; };
  });

  // A cap applied after a follow-the-bottom scroll (keepPopoverInViewport runs
  // a frame later) shrinks the thread under it: scroll to the end again if the
  // reader was there. wasAtBottom still holds the pre-cap state here, since the
  // scroll event from the shrink hasn't fired yet.
  $effect(() => {
    const el = threadEl;
    const popover = el?.closest('.popover');
    if (!el || !popover) return;
    const onResized = () => {
      if (wasAtBottom) el.scrollTop = el.scrollHeight;
      measureScroll(el);
    };
    popover.addEventListener(POPOVER_RESIZED, onResized);
    // The thread's height can also change without either (a window resize
    // moving the cap); keep the fade cue in step.
    const observer = new ResizeObserver(() => measureScroll(el));
    observer.observe(el);
    return () => {
      popover.removeEventListener(POPOVER_RESIZED, onResized);
      observer.disconnect();
    };
  });

  $effect(() => {
    return () => clearTimeout(resetTimeout);
  });

  // Returns the thread root: the comment whose id is its own thread_id (self-referential).
  // Throws if thread is empty — callers rely on this invariant (component only renders with thread.length > 0).
  function threadRoot(): Comment {
    const root = thread.find(c => c.id === c.thread_id) ?? thread[0];
    if (!root) throw new Error('[verso] threadRoot: thread is empty');
    return root;
  }

  async function copyLink() {
    const root = threadRoot();
    // Comments are on the latest revision.
    const url = new URL(addressOfLatest());
    url.hash = new URLSearchParams({ comment: root.id }).toString();
    try {
      await navigator.clipboard.writeText(url.toString());
      clearTimeout(resetTimeout);
      linkCopied = true;
      resetTimeout = setTimeout(() => { linkCopied = false; }, 2000);
    } catch (err) {
      console.error('[verso] Failed to copy link to clipboard', err);
    }
  }

  // Overlapping highlights can open several threads in one popover; Resolve
  // applies to every open root shown.
  let rootCount = $derived(thread.filter(c => !c.parent_comment_id).length);
  let openRoots = $derived(thread.filter(c => !c.parent_comment_id && c.status === 'active'));

  let mounted = true;
  $effect(() => () => { mounted = false; });

  async function resolve() {
    if (resolving || openRoots.length === 0) return;
    resolving = true;
    resolvingRoots = openRoots;
    resolveError = '';
    try {
      // allSettled, so `resolving` stays set until every request is done
      // and a retry can't double-send. Failed roots are rolled back by
      // resolveThread and stay in openRoots for the retry.
      const results = await Promise.allSettled(resolvingRoots.map(root => resolveThread(root)));
      const failed = results.filter(r => r.status === 'rejected');
      if (failed.length === 0) {
        noteAnnotationAction(resolvingRoots.map(root => root.id));
        // Closed and maybe replaced by another thread's popover while the
        // requests ran: onClose would now close that one.
        if (mounted) onClose();
      } else {
        resolveError = resolveFailureMessage(
          failed.map(f => (f as PromiseRejectedResult).reason),
          results.length,
        );
        for (const f of failed) console.error('[verso] Failed to resolve comment', (f as PromiseRejectedResult).reason);
      }
    } finally {
      resolving = false;
      resolvingRoots = [];
    }
  }

  function handleEscape() {
    // While the identity form is open, Escape cancels just the form and
    // keeps the popover and the reply text. Its inputs handle that
    // themselves (and preventDefault); this covers focus on its buttons.
    if (showIdentityForm) showIdentityForm = false;
    else onClose();
  }

  function handleIdentitySaved() {
    showIdentityForm = false;
    if (replyAfterIdentity) submitReply();
  }

  function changeIdentity() {
    replyAfterIdentity = false;
    showIdentityForm = true;
  }

  async function submitReply() {
    if (!replyText.trim() || submitting) return;
    if (!get(effectiveIdentity)) {
      replyAfterIdentity = true;
      showIdentityForm = true;
      return;
    }
    submitting = true;
    replyError = '';
    // Captured so a success after the popover closed (or after more typing)
    // clears only the draft that was actually sent.
    const sentKey = draftKey;
    const sentText = replyText;
    try {
      const root = threadRoot();
      const identity = get(effectiveIdentity) ?? undefined;
      // Flat threading: all replies reference the thread root as their parent.
      // Replies MUST have a null anchor (spec §15.3) — the thread root's anchor
      // is what consumers read; a copied anchor would make the reply's ID
      // preimage depend on the root's mutable re-anchoring state.
      const docId = get(currentDocId);
      const newComment = await postComment(sentText, undefined, root.id, root.id, identity, { docId });
      if (replyDrafts.get(sentKey) === sentText) replyDrafts.delete(sentKey);
      // The reader may have moved to another document while this was in
      // flight; its thread list isn't the one this reply belongs to.
      if (get(currentDocId) !== docId) return;
      justSubmitted = true;
      comments.update(c => {
        const idx = c.findIndex(x => x.id === newComment.id);
        if (idx >= 0) {
          const updated = [...c];
          updated[idx] = newComment;
          return updated;
        }
        return [...c, newComment];
      });
      if (replyText === sentText) replyText = '';
    } catch (e) {
      console.error('Failed to post reply:', e);
      // Shows the server's text for a full document (and how to export it).
      replyError = submitFailureText('reply', e);
    } finally {
      submitting = false;
    }
  }

  function handleKeydown(e: KeyboardEvent) {
    if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) {
      e.preventDefault();
      submitReply();
    }
  }
</script>

{#snippet copyLinkButton()}
  <button
    class="popover-icon-btn"
    onclick={copyLink}
    aria-label={linkCopied ? 'Link copied' : 'Copy link to comment'}
    title={linkCopied ? 'Link copied' : 'Copy link'}
  >
    {#if linkCopied}
      <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true"><polyline points="3,8 6.5,11.5 13,5"/></svg>
    {:else}
      <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true"><path d="M6.5 9.5a3.5 3.5 0 0 0 5 0l2-2a3.5 3.5 0 0 0-5-5L7.5 3.5"/><path d="M9.5 6.5a3.5 3.5 0 0 0-5 0l-2 2a3.5 3.5 0 0 0 5 5l1-1"/></svg>
    {/if}
  </button>
{/snippet}

{#snippet title()}
  {rootCount > 1 ? `${rootCount} comment threads` : 'Comment'}{#if openRoots.length === 0 && !resolving}{' · resolved'}{/if}
{/snippet}

<Popover label="Comment thread" {onClose} onEscape={handleEscape} {returnFocus} {tabAnchor} {title} actions={copyLinkButton}>
  <!-- A thread that scrolls is a tab stop, so the keyboard can reach the
       earlier entries hidden above (not every browser focuses scrollers). -->
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
  <div
    class="popover-thread"
    class:more-above={moreAbove}
    class:more-below={moreBelow}
    bind:this={threadEl}
    onscroll={handleThreadScroll}
    tabindex={threadScrolls ? 0 : undefined}
    role={threadScrolls ? 'region' : undefined}
    aria-label={threadScrolls ? 'Comments' : undefined}
  >
    {#each thread as entry (entry.id)}
      {@const author = commentAuthorLabel(entry, $contributors)}
      <div class="popover-comment">
        <div class="comment-meta">
          <span class="comment-author" title={author.title}><AuthorName {author} /></span>
          <span class="comment-time">{formatAge(entry.created_at)}</span>
        </div>
        <div class="comment-body">{entry.body}</div>
      </div>
    {/each}
  </div>
  <div class="popover-reply">
    {#if showIdentityForm}
      <IdentityForm onSave={handleIdentitySaved} onCancel={() => { showIdentityForm = false; }} />
    {:else}
      <textarea
        class="reply-input"
        placeholder="Reply..."
        bind:value={replyText}
        onkeydown={handleKeydown}
        rows="2"
      ></textarea>
      {#if $effectiveIdentity}
        <div class="reply-identity">
          <IdentityNote identity={$effectiveIdentity} verb="Replying as" onChange={changeIdentity} />
        </div>
      {/if}
      {#if replyError}
        <span class="reply-error" role="alert">{replyError}</span>
      {/if}
      {#if resolveError}
        <span class="reply-error" role="alert">{resolveError}</span>
      {/if}
      <div class="reply-actions">
        {#if openRoots.length > 0 || resolving}
          {@const count = resolving ? resolvingRoots.length : openRoots.length}
          <button
            class="resolve-btn"
            disabled={resolving}
            onclick={resolve}
          >{resolving ? 'Resolving…' : count > 1 ? 'Resolve all' : 'Resolve'}</button>
        {/if}
        <button
          class="reply-submit"
          disabled={!replyText.trim() || submitting}
          onclick={submitReply}
        >Reply</button>
      </div>
    {/if}
  </div>
  <AlsoOnText links={alsoOnText} />
</Popover>

<style>
  /* When DocumentView caps the popover's height (short viewport, keyboard open),
     Popover lays its sections out in a column; let the thread take whatever
     space the reply box leaves, so the thread is the one scroller and the
     reply box stays visible. The thread keeps a minimum height so a tall reply
     section (identity form, enlarged textarea) can't squeeze it to nothing;
     the popover itself scrolls in that case. */
  :global(.popover-anchor[data-capped]) .popover-thread {
    flex: 1 1 auto;
    min-height: 96px;
    max-height: none;
  }

  :global(.popover-anchor[data-capped]) .popover-reply {
    flex-shrink: 0;
  }

  .popover-thread {
    max-height: 300px;
    overflow-y: auto;
    --fade-top: 0px;
    --fade-bottom: 0px;
  }

  /* Fades whichever edge has more entries past it. Transparency only, so
     it shows the popover's own surface in either scheme; set only while
     there is something to fade, so a thread that fits isn't masked. */
  .popover-thread.more-above,
  .popover-thread.more-below {
    mask-image: linear-gradient(
      to bottom,
      transparent,
      #000 var(--fade-top),
      #000 calc(100% - var(--fade-bottom)),
      transparent
    );
  }

  .popover-thread.more-above {
    --fade-top: 28px;
  }

  .popover-thread.more-below {
    --fade-bottom: 28px;
  }

  /* The ring sits inside the thread (the popover clips its children), where
     the fade would dim it; the ring marks the scroll region while focused. */
  .popover-thread:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
    mask-image: none;
  }

  .popover-comment {
    padding: 10px 14px;
    border-bottom: var(--border);
  }

  .comment-meta {
    display: flex;
    align-items: center;
    gap: 8px;
    margin-bottom: 3px;
  }

  .comment-author {
    font-size: var(--font-size-small);
    font-weight: 600;
    color: var(--ink);
  }

  .comment-time {
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
  }

  .comment-body {
    font-size: var(--font-size-small);
    color: var(--ink-dim);
    line-height: 1.5;
  }

  .popover-reply {
    padding: 10px 14px;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .reply-identity {
    margin: 2px 0 6px;
  }

  .reply-actions {
    display: flex;
    justify-content: space-between;
    align-items: center;
  }

  .resolve-btn {
    padding: 4px 10px;
    border: var(--border-strong);
    border-radius: 4px;
    background: none;
    color: var(--ink-dim);
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    cursor: pointer;
  }

  @media (hover: hover) {
    .resolve-btn:hover:not(:disabled) {
      background: var(--bg-sunken);
      color: var(--ink);
    }
  }

  .resolve-btn:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .reply-error {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--diff-del-text);
  }

  .reply-input {
    width: 100%;
    border: var(--border-strong);
    border-radius: 4px;
    padding: 8px 10px;
    font-family: var(--font-body);
    font-size: var(--font-size-small);
    color: var(--ink);
    background: var(--bg);
    resize: vertical;
  }

  .reply-input::placeholder {
    color: var(--ink-ghost);
  }

  .reply-input:focus {
    outline: 2px solid var(--accent);
    outline-offset: -1px;
  }

  .reply-submit {
    margin-left: auto;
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
    .reply-submit:hover:not(:disabled) {
      background: var(--accent-hover);
    }
  }

  .reply-submit:disabled {
    opacity: 0.5;
    cursor: default;
  }

  @media (pointer: coarse) {
    .reply-submit,
    .resolve-btn {
      min-height: 44px;
      padding: 0 16px;
    }
  }
</style>
