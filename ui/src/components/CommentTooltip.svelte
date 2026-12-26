<script lang="ts">
  import { get } from 'svelte/store';
  import { tick } from 'svelte';
  import { getDoc, getRevision, postComment, postSuggestion, StaleRevisionError, UncommittedCopyError } from '../lib/api';
  import { doc, comments, suggestions, effectiveIdentity, currentDocId, selectedRevision } from '../lib/stores';
  import { shownRevision } from '../lib/revisionView';
  import type { Anchor } from '../lib/types';
  import {
    anchorAfterCommit,
    buildAnchorFragment,
    buildAnchorFromUtf16,
    findExactOffsetInMarkdown,
  } from '../lib/anchor';
  import IdentityForm from './IdentityForm.svelte';
  import IdentityNote from './IdentityNote.svelte';
  import { DraftStamp, submitDraft, describeSubmitError } from '../lib/draftSubmit';

  let {
    x,
    y,
    selectedText,
    sourceStart,
    sourceEnd,
    renderedContext,
    selectionOffset,
    headingId = null,
    onClose,
    readOnly = false,
    positionBelow = false,
    composerOpen = $bindable(false),
  }: {
    x: number;
    y: number;
    selectedText: string;
    sourceStart: number;
    sourceEnd: number;
    renderedContext: string;
    selectionOffset: number;
    headingId?: string | null;
    onClose: () => void;
    readOnly?: boolean;
    positionBelow?: boolean;
    composerOpen?: boolean;
  } = $props();

  function buildAnchor(rawContent: string, head: string | null, text: string, sourceStart: number, sourceEnd: number): Anchor {
    // sourceStart/sourceEnd bound the originating element; only match within that range.
    // These bounds and the indexOf search below are UTF-16 code-unit offsets (JavaScript
    // string semantics) — buildAnchorFromUtf16 converts to the USV offsets the anchor
    // format requires (spec §13.1) and captures block-clamped context (spec §13.2).
    const boundedStart = Math.max(0, sourceStart);
    const boundedEnd = Math.min(rawContent.length, Math.max(boundedStart, sourceEnd));
    const boundedContent = rawContent.slice(boundedStart, boundedEnd);
    const localExactIdx = boundedContent.indexOf(text);
    let exactIdx = localExactIdx >= 0 ? boundedStart + localExactIdx : -1;
    let exactLen = text.length;
    if (exactIdx < 0) {
      // A multi-block selection's rendered text (Selection.toString()) has no `- ` list
      // markers or backticks, so the raw-source search above can never match it. Search
      // a whitespace-normalized plain-text rendering of the bounded span instead, and
      // map the hit back to raw-source offsets, so the stored anchor is a tight slice of
      // what was actually selected rather than the whole block-widened span.
      // Parse the whole document, not just the bounded span, and only accept matches
      // inside the bounds: the span can start inside a construct whose opening delimiter
      // lies before it (selecting from inside `code` within `**the `code` here**`), and
      // reference definitions usually live elsewhere in the document.
      const mapped = findExactOffsetInMarkdown(rawContent, text, { start: boundedStart, end: boundedEnd });
      if (mapped) {
        exactIdx = mapped.start;
        exactLen = mapped.end - mapped.start;
      }
    }
    if (exactIdx < 0) {
      console.warn('[verso] Could not locate selectedText in raw Markdown within source bounds; falling back to element boundary offsets', { text, sourceStart, sourceEnd });
    }
    const effectiveStart = exactIdx >= 0 ? exactIdx : sourceStart;
    const effectiveEnd = exactIdx >= 0 ? exactIdx + exactLen : sourceEnd;
    return buildAnchorFromUtf16(rawContent, head || '', effectiveStart, effectiveEnd);
  }

  let showForm = $state(false);
  let mode = $state<'identity' | 'comment' | 'suggest'>('comment');
  let pendingMode: 'comment' | 'suggest' = 'comment';
  let commentText = $state('');
  let replacementText = $state('');
  // Source text the suggestion replaces: the anchor's `exact`, which can include Markdown
  // syntax and unselected text the anchor was widened over (see findExactOffsetInMarkdown).
  // Prefilling the replacement with it, rather than the rendered selection, keeps that
  // text intact unless the author edits it.
  let suggestionSource = $state('');
  let isDeletion = $derived(replacementText === '');
  let submitting = $state(false);
  // The pinned anchor's revision is no longer HEAD; submitting is blocked until the
  // user closes the form and selects again (which remounts this component).
  let anchorStale = $state(false);
  let submitError = $state<{ message: string; retryable: boolean } | null>(null);
  let linkCopied = $state(false);

  // Per-draft identity: a resubmit after a failure reuses the same created_at
  // and anchor, so it hashes to the same id and the server dedupes it if the
  // first attempt actually landed. Both reset after a successful submit.
  const commentStamp = new DraftStamp();
  const suggestionStamp = new DraftStamp();
  let commentAnchor: Anchor | null = null;
  let suggestionAnchor: Anchor | null = null;
  // The text that `suggestionAnchor` was made on.
  let anchorContent = '';
  // An attempt with this anchor was refused until the document is committed.
  let awaitingCommit = false;

  // The content and revision the selection's source offsets refer to, captured when
  // the selection was made (this component is keyed on it and mounts then). Reading
  // the store later could pair these offsets with content a live update replaced, and
  // the server's `from_rev` check would pass against the new HEAD.
  // `d.content` is what's on screen. Reading an old revision leaves `d.head` at the
  // newer HEAD, so the revision is the one shown, not `d.head`.
  const shownDoc = (() => {
    const d = get(doc);
    return {
      content: d?.content || '',
      rev: shownRevision(get(selectedRevision), d?.head),
    };
  })();

  function currentAnchor(): Anchor {
    return buildAnchor(shownDoc.content, shownDoc.rev, selectedText, sourceStart, sourceEnd);
  }

  function preventMouseDown(e: MouseEvent) {
    e.preventDefault();
  }

  function openCommentForm() {
    submitError = null;
    // Pin the anchor now, as for suggestions: a live update while the form is open
    // must not recompute it from new content with this selection's old DOM offsets.
    commentAnchor ??= currentAnchor();
    if (!get(effectiveIdentity)) {
      pendingMode = 'comment';
      mode = 'identity';
    } else {
      mode = 'comment';
    }
    showForm = true;
    composerOpen = true;
  }

  function openSuggestForm() {
    submitError = null;
    // Pin the anchor with the prefill: both describe the same source text, so a live
    // update to the document can't retarget the anchor while the replacement still
    // restores the old text (which would silently undo that update on acceptance).
    suggestionAnchor = currentAnchor();
    anchorContent = shownDoc.content;
    suggestionSource = suggestionAnchor.exact;
    replacementText = suggestionSource;
    if (!get(effectiveIdentity)) {
      pendingMode = 'suggest';
      mode = 'identity';
    } else {
      mode = 'suggest';
    }
    showForm = true;
    composerOpen = true;
  }

  /** The configured author can have been removed since the form opened. */
  function askWhoIsWriting(): boolean {
    if (get(effectiveIdentity) || mode === 'identity') return false;
    pendingMode = mode;
    mode = 'identity';
    return true;
  }

  function handleIdentitySaved() {
    mode = pendingMode;
  }

  // Changing an identity entered earlier: back to the draft on cancel.
  // Locked while a submit is in flight or failed: Retry must send the same
  // identity, so it hashes to the same ID as an attempt that may have landed.
  let identityLocked = $derived(submitting || submitError !== null);

  function changeIdentity() {
    if (mode === 'identity' || identityLocked) return;
    pendingMode = mode;
    mode = 'identity';
  }

  function handleIdentityCancel() {
    if (get(effectiveIdentity)) mode = pendingMode;
    else onClose();
  }

  async function copyLink() {
    const fragment = headingId
      ? '#' + encodeURIComponent(headingId)
      : buildAnchorFragment(selectedText, renderedContext, selectionOffset);
    const url = window.location.origin + window.location.pathname + fragment;
    try {
      await navigator.clipboard.writeText(url);
      linkCopied = true;
      setTimeout(() => { onClose(); }, 800);
    } catch {
      console.error('[verso] Failed to copy link to clipboard');
    }
  }

  async function submitComment() {
    if (!commentText.trim() || submitting || anchorStale) return;
    if (askWhoIsWriting()) return;
    submitting = true;
    submitError = null;

    // Edited text is a new draft: fresh stamp (via the key below) and anchor.
    const draftText = commentText;
    if (commentStamp.isStale(draftText)) commentAnchor = null;
    commentAnchor ??= currentAnchor();
    const anchor = commentAnchor;

    try {
      const identity = get(effectiveIdentity) ?? undefined;
      const docId = get(currentDocId);
      // An empty anchor rev means nothing is committed yet: no HEAD to be stale against.
      const fromRev = anchor.rev || undefined;
      const newComment = await submitDraft(commentStamp, draftText, (opts) =>
        postComment(draftText, anchor, undefined, undefined, identity, { ...opts, docId, fromRev }),
      );
      commentAnchor = null;
      // As for suggestions below: a response that lands after navigating
      // away belongs to the other document.
      if (get(currentDocId) !== docId) return;
      comments.update(c => {
        const idx = c.findIndex(x => x.id === newComment.id);
        if (idx >= 0) {
          const updated = [...c];
          updated[idx] = newComment;
          return updated;
        }
        return [...c, newComment];
      });
      commentText = '';
      onClose();
    } catch (e) {
      console.error('Failed to post comment:', e);
      // Keep the anchor pinned and block resubmitting: rebuilding it would pair the
      // old DOM offsets with the new content and HEAD, and the server would accept it.
      if (e instanceof StaleRevisionError) anchorStale = true;
      const info = describeSubmitError(e);
      submitError = { message: `Couldn't post comment. ${info.message}`, retryable: info.retryable };
    } finally {
      submitting = false;
    }
  }

  async function submitSuggestion() {
    if (replacementText === suggestionSource || submitting || anchorStale) return;
    if (askWhoIsWriting()) return;
    submitting = true;
    submitError = null;

    // Edited text is a new draft and gets a fresh stamp (via the key below), but keeps
    // the anchor pinned when the form opened: the replacement was prefilled from it.
    // If the head moved since then, the anchor's start/end are stale against it; that is
    // expected, since the anchor carries its `rev` and server-side reanchoring maps it
    // onto the newer revision, as for any annotation made against an older revision.
    const draftText = replacementText;
    let anchor = suggestionAnchor ??= currentAnchor();
    // A commit may have come since an attempt was refused for lack of one.
    const wasAwaitingCommit = awaitingCommit;
    let otherTextCommitted = false;

    try {
      const identity = get(effectiveIdentity) ?? undefined;
      const docId = get(currentDocId);
      const s = await submitDraft(suggestionStamp, draftText, async (opts) => {
        if (wasAwaitingCommit) {
          // Ask the server: this page may not follow the file, and may show later edits.
          const { head } = await getDoc(docId, opts.signal);
          if (head && head !== anchor.rev) {
            const { content } = await getRevision(head, docId, opts.signal);
            const committed = anchorAfterCommit(anchor, anchorContent, content, head);
            if (committed) {
              suggestionAnchor = anchor = committed;
              anchorContent = content;
              awaitingCommit = false;
            } else {
              otherTextCommitted = true;
            }
          }
        }
        return postSuggestion(draftText, anchor, identity, { ...opts, fromRev: anchor.rev || undefined }, docId);
      });
      suggestionAnchor = null;
      // Don't add it to another document's list if the reader navigated away.
      if (get(currentDocId) === docId) suggestions.update(all => {
        const idx = all.findIndex(x => x.id === s.id);
        if (idx >= 0) { const next = [...all]; next[idx] = s; return next; }
        return [...all, s];
      });
      replacementText = '';
      onClose();
    } catch (e) {
      console.error('Failed to post suggestion:', e);
      if (e instanceof UncommittedCopyError) awaitingCommit = true;
      if (e instanceof StaleRevisionError && wasAwaitingCommit && !otherTextCommitted) {
        awaitingCommit = true;
        submitError = { message: "Couldn't post suggestion. The document was committed just now. Try again.", retryable: true };
        return;
      }
      if (e instanceof StaleRevisionError) anchorStale = true;
      const info = describeSubmitError(e);
      submitError = { message: `Couldn't post suggestion. ${info.message}`, retryable: info.retryable };
    } finally {
      submitting = false;
    }
  }

  function handleKeydown(e: KeyboardEvent) {
    if (e.key === 'Enter') {
      if (mode === 'suggest') {
        if (e.metaKey || e.ctrlKey) {
          e.preventDefault();
          submitSuggestion();
        }
      } else if (!e.shiftKey && !e.isComposing) {
        e.preventDefault();
        submitComment();
      }
    }
    if (e.key === 'Escape') {
      // Handled here; don't let it also close an open comment/suggestion popover.
      e.preventDefault();
      onClose();
    }
  }

  let tooltipEl: HTMLDivElement | undefined;
  let commentTextareaEl: HTMLTextAreaElement | undefined = $state();
  let suggestTextareaEl: HTMLTextAreaElement | undefined = $state();
  let yAdjust = $state(0);
  // A form taller than this scrolls (see .tooltip-form).
  let visibleHeight = $state(window.visualViewport?.height ?? window.innerHeight);

  // Focus the form's textarea so typing and Cmd+A act on the draft rather
  // than the page. A suggestion's caret goes after its prefilled text.
  $effect(() => {
    if (!showForm || mode === 'identity') return;
    const suggest = mode === 'suggest';
    tick().then(() => {
      const el = suggest ? suggestTextareaEl : commentTextareaEl;
      if (!el) return;
      el.focus();
      if (suggest) el.setSelectionRange(el.value.length, el.value.length);
    });
  });

  function reposition() {
    if (!tooltipEl) return;
    const vv = window.visualViewport;
    if (!vv) return;
    const vvTop = vv.offsetTop;
    const vvBottom = vvTop + vv.height;
    visibleHeight = vv.height;
    const h = tooltipEl.getBoundingClientRect().height;
    // Compute where top/bottom land when yAdjust = 0, so yAdjust is an
    // absolute offset from y rather than a delta from the current position.
    const baseBottom = positionBelow ? y + h : y;
    const baseTop    = positionBelow ? y     : y - h;
    let adjust = 0;
    if (baseBottom > vvBottom - 8) {
      adjust = vvBottom - 8 - baseBottom;
    }
    if (baseTop + adjust < vvTop + 8) {
      adjust = vvTop + 8 - baseTop;
    }
    yAdjust = adjust;
  }

  $effect(() => {
    const vv = window.visualViewport;
    if (!vv) return;
    vv.addEventListener('resize', reposition);
    vv.addEventListener('scroll', reposition);
    reposition();
    // For what changes the height by itself, such as opening the note on how to
    // change the author, or dragging the text box larger.
    const observer = typeof ResizeObserver !== 'undefined' ? new ResizeObserver(reposition) : null;
    if (tooltipEl) observer?.observe(tooltipEl);
    return () => {
      observer?.disconnect();
      vv.removeEventListener('resize', reposition);
      vv.removeEventListener('scroll', reposition);
    };
  });

  $effect(() => {
    // Re-clamp after DOM settles when tooltip size or position changes
    // (showForm/mode toggle and the submit error change height; y prop
    // updates change baseline).
    void showForm; void mode; void y; void submitError;
    tick().then(reposition);
  });
</script>

<div class="tooltip" class:position-below={positionBelow} style="left: {x}px; top: {y + yAdjust}px; --visible-height: {visibleHeight}px;" bind:this={tooltipEl}>
  {#if !showForm}
    <div class="tooltip-buttons">
      {#if !readOnly}
        <button class="tooltip-btn" onmousedown={preventMouseDown} onclick={openCommentForm}>+ Comment</button>
        <button class="tooltip-btn tooltip-suggest-btn" onmousedown={preventMouseDown} onclick={openSuggestForm}>
          <svg width="11" height="11" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true"><path d="M11 2l3 3-8 8H3v-3L11 2z"/></svg>
          Suggest
        </button>
      {/if}
      <button
        class="tooltip-btn tooltip-link-btn"
        onmousedown={preventMouseDown}
        onclick={copyLink}
        aria-label={linkCopied ? 'Link copied' : 'Copy link to selection'}
        title={linkCopied ? 'Link copied' : 'Copy link'}
      >
        {#if linkCopied}
          <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" aria-hidden="true"><polyline points="3,8 6.5,11.5 13,5"/></svg>
        {:else}
          <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" aria-hidden="true"><path d="M6.5 9.5a3.5 3.5 0 0 0 5 0l2-2a3.5 3.5 0 0 0-5-5L7.5 3.5"/><path d="M9.5 6.5a3.5 3.5 0 0 0-5 0l-2 2a3.5 3.5 0 0 0 5 5l1-1"/></svg>
        {/if}
      </button>
    </div>
  {:else if mode === 'identity'}
    <div class="tooltip-form">
      <IdentityForm onSave={handleIdentitySaved} onCancel={handleIdentityCancel} />
    </div>
  {:else if mode === 'comment'}
    <div class="tooltip-form">
      <div class="tooltip-selection">"{selectedText.slice(0, 60)}{selectedText.length > 60 ? '...' : ''}"</div>
      <textarea
        class="tooltip-input"
        placeholder="Add a comment..."
        bind:value={commentText}
        bind:this={commentTextareaEl}
        onkeydown={handleKeydown}
        rows="3"
      ></textarea>
      {#if submitError}
        <div class="tooltip-error" role="alert">
          <span>{submitError.message} Your text is kept.</span>
          {#if submitError.retryable}
            <button class="tooltip-retry" onclick={submitComment} disabled={submitting}>Retry</button>
          {/if}
        </div>
      {/if}
      {#if $effectiveIdentity}
        <div class="tooltip-identity">
          <IdentityNote identity={$effectiveIdentity} verb="Commenting as" onChange={identityLocked ? undefined : changeIdentity} />
        </div>
      {/if}
      <div class="tooltip-actions">
        <button class="tooltip-cancel" onclick={onClose}>Cancel</button>
        <button
          class="tooltip-submit"
          disabled={!commentText.trim() || submitting || anchorStale}
          onclick={submitComment}
        >Comment</button>
      </div>
    </div>
  {:else}
    <div class="tooltip-form">
      <div class="tooltip-suggest-label">Current</div>
      <div class="tooltip-selection tooltip-del">"{suggestionSource.slice(0, 60)}{suggestionSource.length > 60 ? '...' : ''}"</div>
      <div class="tooltip-suggest-label">{isDeletion ? 'Delete (no replacement)' : 'Replace with'}</div>
      <textarea
        class="tooltip-input"
        class:tooltip-input-del={isDeletion}
        placeholder={isDeletion ? 'Leave empty to delete this span' : 'Replace with... (clear to delete)'}
        bind:value={replacementText}
        bind:this={suggestTextareaEl}
        onkeydown={handleKeydown}
        rows="3"
      ></textarea>
      {#if submitError}
        <div class="tooltip-error" role="alert">
          <span>{submitError.message} Your text is kept.</span>
          {#if submitError.retryable}
            <button class="tooltip-retry" onclick={submitSuggestion} disabled={submitting}>Retry</button>
          {/if}
        </div>
      {/if}
      {#if $effectiveIdentity}
        <div class="tooltip-identity">
          <IdentityNote identity={$effectiveIdentity} verb="Suggesting as" onChange={identityLocked ? undefined : changeIdentity} />
        </div>
      {/if}
      <div class="tooltip-actions">
        <button class="tooltip-cancel" onclick={onClose}>Cancel</button>
        <button
          class="tooltip-submit"
          class:tooltip-submit-del={isDeletion}
          disabled={replacementText === suggestionSource || submitting || anchorStale}
          onclick={submitSuggestion}
        >{isDeletion ? 'Suggest deletion' : 'Suggest'}</button>
      </div>
    </div>
  {/if}
</div>

<style>
  .tooltip {
    position: fixed;
    transform: translateX(-50%) translateY(-100%);
    z-index: 20;
  }

  .tooltip.position-below {
    transform: translateX(-50%) translateY(0);
  }

  .tooltip-buttons {
    display: flex;
    gap: 4px;
    background: var(--bg);
    border-radius: 6px;
    padding: 3px;
    box-shadow: 0 2px 8px rgba(0, 0, 0, 0.15);
  }

  .tooltip-btn {
    padding: 4px 12px;
    /* Transparent so the outlined Suggest button is the same height. */
    border: 1px solid transparent;
    border-radius: 4px;
    background: var(--accent);
    color: var(--bg);
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    cursor: pointer;
    white-space: nowrap;
  }

  @media (hover: hover) {
    .tooltip-btn:hover {
      background: var(--accent-hover);
    }
  }

  /* Hierarchy: Comment is primary (accent fill), Suggest secondary
     (outline), Copy link a quiet icon button. */
  .tooltip-suggest-btn {
    background: none;
    color: var(--ink-dim);
    border: var(--border-strong);
    display: flex;
    align-items: center;
    gap: 4px;
  }

  .tooltip-link-btn {
    background: none;
    color: var(--ink-faint);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 4px 7px;
  }

  @media (hover: hover) {
    .tooltip-suggest-btn:hover,
    .tooltip-link-btn:hover {
      background: var(--bg-raised);
      color: var(--ink);
    }
  }

  .tooltip-suggest-label {
    font-size: var(--font-size-xs);
    font-family: var(--font-mono);
    color: var(--ink-faint);
    text-transform: uppercase;
    letter-spacing: 0.04em;
    margin-bottom: 2px;
  }

  .tooltip-del {
    text-decoration: line-through;
    color: var(--ink-faint);
    border-left: 3px solid var(--suggestion-del-border);
    padding-left: 6px;
    margin-bottom: 8px;
  }

  .tooltip-input-del {
    border-color: var(--suggestion-del-border);
  }

  .tooltip-form {
    background: var(--bg-raised);
    border: var(--border-strong);
    border-radius: 6px;
    padding: 12px;
    width: 300px;
    /* Leaves the 8px that reposition() keeps on each side. */
    max-height: calc(var(--visible-height) - 16px);
    overflow-y: auto;
    overscroll-behavior: contain;
    box-shadow: 0 4px 24px rgba(0, 0, 0, 0.15);
  }

  .tooltip-selection {
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
    font-style: italic;
    margin-bottom: 8px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .tooltip-input {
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

  .tooltip-input::placeholder {
    color: var(--ink-ghost);
  }

  .tooltip-input:focus {
    outline: 2px solid var(--accent);
    outline-offset: -1px;
  }

  .tooltip-identity {
    margin-top: 6px;
  }

  .tooltip-actions {
    display: flex;
    justify-content: flex-end;
    gap: 6px;
    margin-top: 8px;
  }

  .tooltip-error {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 8px;
    margin-top: 8px;
    font-size: var(--font-size-xs);
    color: var(--diff-del-text);
  }

  .tooltip-retry {
    flex-shrink: 0;
    padding: 2px 8px;
    border: 1px solid currentColor;
    border-radius: 4px;
    background: none;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: inherit;
    cursor: pointer;
  }

  .tooltip-retry:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .tooltip-cancel {
    padding: 4px 10px;
    border: var(--border);
    border-radius: 4px;
    background: none;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    cursor: pointer;
  }

  .tooltip-submit {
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
    .tooltip-submit:hover:not(:disabled) {
      background: var(--accent-hover);
    }
  }

  /* After .tooltip-submit and its hover so the deletion fill wins. */
  .tooltip-submit.tooltip-submit-del {
    background: var(--del-fill);
  }

  @media (hover: hover) {
    .tooltip-submit.tooltip-submit-del:hover:not(:disabled) {
      background: var(--del-fill-hover);
    }
  }

  .tooltip-submit:disabled {
    opacity: 0.5;
    cursor: default;
  }

  @media (max-width: 600px) {
    .tooltip-form {
      width: calc(100vw - 32px);
      max-width: 300px;
    }
  }

  @media (pointer: coarse) {
    .tooltip-btn {
      min-height: 44px;
      padding: 0 14px;
    }

    .tooltip-link-btn {
      min-width: 44px;
      padding: 0;
    }

    .tooltip-cancel,
    .tooltip-submit,
    .tooltip-retry {
      min-height: 44px;
      padding: 0 14px;
    }
  }
</style>
