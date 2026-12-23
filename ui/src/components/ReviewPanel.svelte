<script lang="ts">
  import { get } from 'svelte/store';
  import { tick } from 'svelte';
  import { comments, doc, contributors, suggestions, scrollToAnchorRequest, showSuggestionHistory, showResolvedComments, effectiveIdentity, reviewPanelScrollToThread, reviewPanelScrollToSuggestion, currentDocId, openThreadRequest, reviewPanelOpen, selectedRevision, revisions, viewMode, editMode } from '../lib/stores';
  import { oldRevisionView, viewRevision } from '../lib/revisionView';
  import { contributorLabel as labelFor, commentAuthorLabel, type AuthorLabel } from '../lib/contributor';
  import AuthorName from './AuthorName.svelte';
  import type { Comment, Suggestion } from '../lib/types';
  import { findTextInDom, findTextBySourcePosition, referenceDefinitionsSource, buildTextIndex, buildSourceElementIndex } from '../lib/anchor';
  import { acceptSuggestion, rejectSuggestion, writeErrorMessage } from '../lib/api';
  import { detachedAnchor, focusDropped, watchLeave, keepHeldRows, patchIfUnreplaced, refusalPatch, suggestionActionErrorMessage, undoErrorMessage } from '../lib/suggestionState';
  import { resolveThread } from '../lib/resolve';
  import SuggestionPreview from './SuggestionPreview.svelte';
  import { sectionHeading } from '../lib/suggestionPreview';
  import { formatAge, fullTimestamp } from '../lib/revisionList';
  import { panelFocus } from '../lib/panelFocus';
  import { scrollBehavior } from '../lib/scroll';
  import { truncate, bodyPreview as previewOf, previewReplies, capReplies, earlierRepliesLabel } from '../lib/threadPreview';

  // The document's link reference definitions, so anchors widened over a reference
  // link (`[text][ref]`) resolve even though `exact` doesn't contain `[ref]: ...`.
  const docDefinitions = () => referenceDefinitionsSource(get(doc)?.content ?? '');

  // Comments and suggestions belong to the latest revision; an older one on
  // screen doesn't show them (see DocumentView).
  const viewingOldRevision = $derived(oldRevisionView($selectedRevision, $doc?.head, $revisions) !== null);

  // Cards lead into the rendered document, which isn't mounted while editing
  // or comparing revisions; there a click does nothing, as before.
  const documentShown = () => get(viewMode) === 'doc' && !get(editMode);

  /**
   * Make sure the latest revision is on screen and its highlights are drawn
   * before acting on a card. Returns false if going back failed.
   */
  async function showLatest(): Promise<boolean> {
    if (!oldRevisionView(get(selectedRevision), get(doc)?.head, get(revisions))) return true;
    try {
      await viewRevision(null);
    } catch {
      return false;
    }
    // One tick renders the restored text, the next lets DocumentView draw
    // its highlights over it.
    await tick();
    await tick();
    return true;
  }

  // On a phone the panel covers the document; get it out of the way of the
  // passage (and the thread popover) a card click leads to. Focus goes to the
  // thread's highlight first, so closing the panel doesn't send it back to the
  // toolbar; the popover takes it from there when it opens.
  function revealDocument(rootId: string) {
    if (!window.matchMedia('(max-width: 600px)').matches) return;
    const mark = Array.from(document.querySelectorAll<HTMLElement>('.content-area .prose mark.comment-hl'))
      .find(m => (m.dataset.commentIds ?? '').split(',').includes(rootId));
    if (mark && panelBodyEl?.contains(document.activeElement)) mark.focus({ preventScroll: true });
    reviewPanelOpen.set(false);
  }

  // ---------------------------------------------------------------------------
  // Comments
  // ---------------------------------------------------------------------------

  interface Thread {
    root: Comment;
    replies: number;
    replyComments: Comment[];
  }

  interface ThreadCollection {
    open: Thread[];
    resolved: Thread[];
  }

  function buildThreads(allComments: Comment[]): ThreadCollection {
    // Dedup all comments by id first so the last-occurrence (most recently WS-updated)
    // version of each comment wins throughout — a root resolved/deleted by a later
    // duplicate is correctly excluded, and reply counts reflect the latest status.
    const commentMap = new Map<string, Comment>();
    for (const c of allComments) {
      commentMap.set(c.id, c);
    }
    const dedupedComments = [...commentMap.values()];

    const openRootMap = new Map<string, Comment>();
    const resolvedRootMap = new Map<string, Comment>();
    for (const c of dedupedComments) {
      if (c.parent_comment_id) continue;
      if (c.status === 'active') {
        openRootMap.set(c.id, c);
      } else if (c.status === 'resolved') {
        resolvedRootMap.set(c.id, c);
      }
    }

    const replyCount = new Map<string, number>();
    const replyMap = new Map<string, Comment[]>();
    for (const c of dedupedComments) {
      if (!c.parent_comment_id) continue;
      if (c.status === 'active') {
        replyCount.set(c.thread_id, (replyCount.get(c.thread_id) ?? 0) + 1);
      }
      if (c.status === 'active' || c.status === 'resolved') {
        const list = replyMap.get(c.thread_id) ?? [];
        list.push(c);
        replyMap.set(c.thread_id, list);
      }
    }

    function sortAndMap(roots: Map<string, Comment>): Thread[] {
      return [...roots.values()]
        .sort((a, b) => {
          if (!a.anchor && !b.anchor) return 0;
          if (!a.anchor) return -1;
          if (!b.anchor) return 1;
          return a.anchor.start - b.anchor.start;
        })
        .map(root => ({
          root,
          replies: replyCount.get(root.thread_id) ?? 0,
          replyComments: (replyMap.get(root.thread_id) ?? []).sort((a, b) => {
            const createdAtOrder = a.created_at.localeCompare(b.created_at);
            return createdAtOrder !== 0 ? createdAtOrder : a.id.localeCompare(b.id);
          }),
        }));
    }

    return { open: sortAndMap(openRootMap), resolved: sortAndMap(resolvedRootMap) };
  }

  const threadCollection = $derived(buildThreads($comments));
  const openThreads = $derived(threadCollection.open);
  const resolvedThreads = $derived(threadCollection.resolved);
  const commentCount = $derived(openThreads.length);

  let staleThreadIds = $state(new Set<string>());
  let expandedThreadIds = $state(new Set<string>());
  // Incremented each time the effect fires; checked after tick() to discard stale results.
  let staleCheckRunId = 0;

  $effect(() => {
    // Reading $doc, $comments, and threads synchronously registers them as reactive
    // dependencies so the effect re-runs whenever any of them change.
    void $doc;
    void $comments;
    // Anchors are checked against the latest text; an older revision on
    // screen says nothing about them, so keep the last result.
    if (viewingOldRevision) return;
    // Include resolved threads when visible so stale resolved threads also get detected
    // and don't falsely show a pointer cursor that silently does nothing on click.
    const currentThreads = $showResolvedComments
      ? [...openThreads, ...resolvedThreads]
      : openThreads; // capture snapshot before crossing async boundary
    const runId = ++staleCheckRunId;
    tick().then(() => {
      if (runId !== staleCheckRunId) return; // a newer run superseded this one
      const article = document.querySelector<Element>('.prose:not(.prose-diff)');
      if (!article) {
        // No prose visible (e.g. diff view) — treat all anchored threads as stale so
        // they appear dimmed/disabled rather than falsely clickable.
        staleThreadIds = new Set(
          currentThreads.filter(t => t.root.anchor).map(t => t.root.id),
        );
        return;
      }
      const sourceIndex = buildSourceElementIndex(article);
      const index = buildTextIndex(article);
      const newStale = new Set<string>();
      const definitions = docDefinitions();
      for (const { root } of currentThreads) {
        if (!root.anchor) continue;
        const range =
          findTextBySourcePosition(article, root.anchor.exact, root.anchor.start, root.anchor.end, sourceIndex, definitions) ??
          findTextInDom(article, root.anchor.exact, root.anchor.prefix || undefined, root.anchor.suffix || undefined, index, definitions);
        if (!range) {
          newStale.add(root.id);
        }
      }
      staleThreadIds = newStale;
    });
  });

  async function handleThreadClick(root: Comment) {
    if (!root.anchor || staleThreadIds.has(root.id)) {
      const next = new Set(expandedThreadIds);
      if (next.has(root.id)) {
        next.delete(root.id);
      } else {
        next.add(root.id);
      }
      expandedThreadIds = next;
      return;
    }
    // Scroll to the passage and open its thread, so the replies the card
    // counts can be read and answered.
    if (!documentShown()) return;
    const docId = get(currentDocId);
    if (!(await showLatest())) return;
    // The reader may have moved on during the wait.
    if (!documentShown() || get(currentDocId) !== docId) return;
    revealDocument(root.id);
    openThreadRequest.set(root.id);
  }

  // Per-thread loading/error state for resolve actions
  let resolving = $state<Record<string, boolean>>({});
  let commentRowErrors = $state<Record<string, string>>({});

  async function handleResolve(root: Comment) {
    if (resolving[root.id]) return;
    resolving = { ...resolving, [root.id]: true };
    commentRowErrors = { ...commentRowErrors, [root.id]: '' };
    try {
      await resolveThread(root);
    } catch (e) {
      commentRowErrors = { ...commentRowErrors, [root.id]: writeErrorMessage(e, 'Failed to resolve.') };
      console.error(e);
    } finally {
      resolving = { ...resolving, [root.id]: false };
    }
  }

  // ---------------------------------------------------------------------------
  // Suggestions
  // ---------------------------------------------------------------------------

  // Shared deduped base so pendingCount badge and rendered list always reflect the
  // same set of suggestions (guards against the badge showing a higher count than
  // the keyed {#each} in the case where duplicates slip into the store).
  const dedupedSuggestions = $derived([...new Map($suggestions.map(s => [s.id, s])).values()]);
  const pendingCount = $derived(dedupedSuggestions.filter(s => s.status === 'pending').length);
  // The "show all" toggle only reveals accepted/rejected/not-applicable
  // suggestions, so hide it when there are none. Keep it while history is on
  // so the user can always switch back.
  const hasSuggestionHistory = $derived(dedupedSuggestions.some(s => s.status !== 'pending'));

  // Rows a refusal resolved, each with the id of the row above it (null when
  // first) when the action started. A resolved row's anchor isn't re-anchored
  // like pending ones', so sorting by it can move the row under the pointer;
  // it keeps its slot until the panel is next opened or the document changes.
  let heldAfter = $state<Record<string, string | null>>({});
  let heldDocId: string | null = null;
  $effect(() => {
    const docId = $currentDocId;
    if (docId !== heldDocId) {
      heldDocId = docId;
      heldAfter = {};
    }
  });

  const sortedSuggestions = $derived(
    [...dedupedSuggestions]
      .filter(s => {
        // A row with an action error stays, so a refusal that resolves it
        // (409 "already accepted") still shows why.
        if ($showSuggestionHistory || s.status === 'pending' || rowErrors[s.id]) return true;
        // Always surface a user's own rejected suggestions so they can undo.
        return (
          s.status === 'rejected' &&
          !!$effectiveIdentity?.email &&
          !!s.contributor_email &&
          s.contributor_email.toLowerCase() === $effectiveIdentity.email.toLowerCase()
        );
      })
      .sort((a, b) => a.anchor.start - b.anchor.start),
  );
  // Rows a refusal resolved stay where they were (see `holdRow`).
  const visibleSuggestions = $derived(keepHeldRows(sortedSuggestions, heldAfter));

  // Each card's section, worked out when the list or the document changes
  // rather than on every render. The latest revision only: an old one may not
  // have the section.
  const sections = $derived(
    viewingOldRevision
      ? new Map<string, string | null>()
      : new Map(visibleSuggestions.map(s => [s.id, sectionHeading($doc?.content ?? null, s.anchor)])),
  );

  async function jumpToSuggestion(s: Suggestion) {
    if (!documentShown()) return;
    const docId = get(currentDocId);
    if (!(await showLatest())) return;
    if (!documentShown() || get(currentDocId) !== docId) return;
    scrollToAnchorRequest.set(s.anchor);
  }

  // A click on the card's preview jumps like its button, unless it was on a control
  // (Show all) or ended a text selection.
  function onCardClick(e: MouseEvent, s: Suggestion) {
    const target = e.target as Element | null;
    if (target?.closest('button')) return;
    // Only a selection inside this card: one elsewhere shouldn't swallow the click.
    const sel = window.getSelection();
    if (sel?.toString() && sel.anchorNode && (e.currentTarget as Node).contains(sel.anchorNode)) return;
    jumpToSuggestion(s);
  }

  // Per-suggestion loading/error state
  let accepting = $state<Record<string, boolean>>({});
  let rejecting = $state<Record<string, boolean>>({});
  let undoing = $state<Record<string, boolean>>({});
  let rowErrors = $state<Record<string, string>>({});
  /** The id of the row above `s` in the list, or null when it is first. */
  function rowAbove(s: Suggestion): string | null {
    const i = visibleSuggestions.findIndex(x => x.id === s.id);
    return i > 0 ? visibleSuggestions[i - 1].id : null;
  }

  const rowEl = (id: string) =>
    document.querySelector(`.suggestion-item[data-suggestion-id="${CSS.escape(id)}"]`);

  /** Which of the row's buttons has focus (its class), if any. Read before
   *  the optimistic update, which unmounts the row's buttons. */
  function focusedRowButton(s: Suggestion): string | null {
    const a = document.activeElement;
    if (!(a instanceof HTMLButtonElement) || !rowEl(s.id)?.contains(a)) return null;
    return a.classList.contains('btn-accept') ? '.btn-accept' : a.classList.contains('btn-reject') ? '.btn-reject' : null;
  }

  /** After a failed accept or reject: keep a row a refusal resolved in its
   *  slot, and if the button that had focus is gone, put focus back on it
   *  (only while the row is pending again: a resolved row's Undo shares the
   *  Accept styling, and Enter there would reopen the suggestion) or else on
   *  the row's explanation, so keyboard users keep their place. Focus
   *  elsewhere is left alone. */
  async function afterFailure(s: Suggestion, e: unknown, above: string | null, button: string | null) {
    if (refusalPatch(e).status) heldAfter = { ...heldAfter, [s.id]: above };
    if (!button) return;
    await tick();
    if (!focusDropped()) return;
    const row = rowEl(s.id);
    const pending = get(suggestions).find(x => x.id === s.id)?.status === 'pending';
    ((pending ? row?.querySelector<HTMLElement>(button) : null) ?? row?.querySelector<HTMLElement>('.row-error'))?.focus();
  }

  async function handleAccept(s: Suggestion) {
    if (accepting[s.id] || rejecting[s.id] || undoing[s.id]) return;
    accepting = { ...accepting, [s.id]: true };
    rowErrors = { ...rowErrors, [s.id]: '' };
    const docId = $currentDocId;
    const moved = () => get(currentDocId) !== docId;
    // Optimistic update. Keep the object it writes: the rollback below applies
    // only while it is still in the store, i.e. no WS event or refetch has
    // since replaced it with server data.
    const above = rowAbove(s);
    const button = focusedRowButton(s);
    // A press or focus outside the row while the request is out cancels
    // putting focus back (`afterFailure`).
    const leave = button ? watchLeave(() => rowEl(s.id)) : null;
    suggestions.update(all => all.map(x => x.id === s.id ? { ...x, status: 'accepted' as const } : x));
    const optimistic = get(suggestions).find(x => x.id === s.id);
    let failure: { e: unknown } | null = null;
    try {
      const updated = await acceptSuggestion(s.id, docId, $effectiveIdentity ?? undefined);
      // The reader moved to another document: this result is the old one's.
      if (moved()) return;
      suggestions.update(all => all.map(x => x.id === updated.id ? updated : x));
    } catch (e) {
      if (moved()) return;
      // Roll back to pending, or to what the refusal says (already resolved,
      // stale, orphaned) so Accept isn't offered again.
      suggestions.update(all => patchIfUnreplaced(all, optimistic, { status: 'pending', ...refusalPatch(e) }));
      rowErrors = { ...rowErrors, [s.id]: suggestionActionErrorMessage(e, 'Failed to accept.') };
      failure = { e };
      console.error(e);
    } finally {
      accepting = { ...accepting, [s.id]: false };
      leave?.stop();
    }
    if (failure) await afterFailure(s, failure.e, above, leave?.left() ? null : button);
  }

  async function handleReject(s: Suggestion) {
    if (accepting[s.id] || rejecting[s.id] || undoing[s.id]) return;
    rejecting = { ...rejecting, [s.id]: true };
    rowErrors = { ...rowErrors, [s.id]: '' };
    const docId = $currentDocId;
    const moved = () => get(currentDocId) !== docId;
    // Optimistic update. Keep the object it writes: the rollback below applies
    // only while it is still in the store, i.e. no WS event or refetch has
    // since replaced it with server data.
    const above = rowAbove(s);
    const button = focusedRowButton(s);
    // A press or focus outside the row while the request is out cancels
    // putting focus back (`afterFailure`).
    const leave = button ? watchLeave(() => rowEl(s.id)) : null;
    suggestions.update(all => all.map(x => x.id === s.id ? { ...x, status: 'rejected' as const } : x));
    const optimistic = get(suggestions).find(x => x.id === s.id);
    let failure: { e: unknown } | null = null;
    try {
      const updated = await rejectSuggestion(s.id, docId, $effectiveIdentity ?? undefined);
      // The reader moved to another document: this result is the old one's.
      if (moved()) return;
      suggestions.update(all => all.map(x => x.id === updated.id ? updated : x));
    } catch (e) {
      if (moved()) return;
      // Roll back to pending, or to what the refusal says (already resolved,
      // stale, orphaned) so Accept isn't offered again.
      suggestions.update(all => patchIfUnreplaced(all, optimistic, { status: 'pending', ...refusalPatch(e) }));
      rowErrors = { ...rowErrors, [s.id]: suggestionActionErrorMessage(e, 'Failed to reject.') };
      failure = { e };
      console.error(e);
    } finally {
      rejecting = { ...rejecting, [s.id]: false };
      leave?.stop();
    }
    if (failure) await afterFailure(s, failure.e, above, leave?.left() ? null : button);
  }

  async function handleUndo(s: Suggestion) {
    if (accepting[s.id] || rejecting[s.id] || undoing[s.id]) return;
    undoing = { ...undoing, [s.id]: true };
    rowErrors = { ...rowErrors, [s.id]: '' };
    const docId = $currentDocId;
    const moved = () => get(currentDocId) !== docId;
    try {
      const updated = await acceptSuggestion(s.id, docId, $effectiveIdentity ?? undefined);
      // The reader moved to another document: this result is the old one's.
      if (moved()) return;
      suggestions.update(all => all.map(x => x.id === updated.id ? updated : x));
    } catch (e) {
      if (moved()) return;
      rowErrors = { ...rowErrors, [s.id]: undoErrorMessage(e) };
      console.error(e);
    } finally {
      undoing = { ...undoing, [s.id]: false };
    }
  }

  // ---------------------------------------------------------------------------
  // Shared helpers
  // ---------------------------------------------------------------------------

  function commentAuthor(c: Comment): AuthorLabel {
    return commentAuthorLabel(c, $contributors);
  }

  function suggestionAuthor(s: Suggestion): AuthorLabel {
    return labelFor(s.contributor, $contributors, s.contributor_name);
  }

  /** Spoken suffix for a jump button whose replies are previewed inline. */
  function replyCountLabel(n: number): string {
    return n === 0 ? '' : `, ${n} ${n === 1 ? 'reply' : 'replies'}`;
  }

  function threadDescriptionId(root: Comment): string {
    return `thread-desc-${root.id}`;
  }

  /** Shown, quietly, for a reply whose body is only whitespace. */
  const EMPTY_REPLY = '(empty)';

  /** A reply's one-line preview, or the placeholder for a blank body. */
  function replyPreview(c: Comment): string {
    return previewOf(c.body) || EMPTY_REPLY;
  }

  function threadDescription(rootPreview: string, earlier: number, replies: Comment[]): string {
    return [
      rootPreview,
      earlier > 0 ? earlierRepliesLabel(earlier) : '',
      ...replies.map(r => `${commentAuthor(r).label}${r.status === 'resolved' ? ' (resolved)' : ''}: ${replyPreview(r)}`),
    ]
      .filter(Boolean)
      // End each part as a sentence so screen readers pause between them.
      .map(part => (/[.!?…]$/.test(part) ? part : `${part}.`))
      .join(' ');
  }

  let panelBodyEl: HTMLElement | null = $state(null);

  $effect(() => {
    const threadId = $reviewPanelScrollToThread;
    if (!threadId) return;
    // Consume the request immediately so a re-mount doesn't re-fire it.
    reviewPanelScrollToThread.set(null);
    // First tick: let Svelte flush the null write before mutating expandedThreadIds.
    tick().then(() => {
      expandedThreadIds = new Set([...expandedThreadIds, threadId]);
      // Second tick: let Svelte render the expanded thread content before scrolling.
      return tick();
    }).then(() => {
      const el = panelBodyEl?.querySelector<HTMLElement>(`[data-thread-id="${CSS.escape(threadId)}"]`);
      el?.scrollIntoView({ behavior: scrollBehavior(), block: 'start' });
    });
  });

  $effect(() => {
    const id = $reviewPanelScrollToSuggestion;
    if (!id) return;
    reviewPanelScrollToSuggestion.set(null);
    tick().then(() => rowEl(id)?.scrollIntoView({ behavior: scrollBehavior(), block: 'start' }));
  });
</script>

<!-- One-line reply previews inside an anchored thread's jump button: spans only,
     since a <button> may hold phrasing content and nothing interactive. The
     button's aria-label hides its content from screen readers, so a hidden
     plain-text copy (root preview, then each reply) is its aria-describedby.
     Only the newest few show, so a long thread stays shorter than the panel;
     the popover the button opens has them all. -->
{#snippet replyPreviews(root: Comment, rootPreview: string, replies: Comment[])}
  {@const { shown, earlier } = capReplies(replies)}
  <span id={threadDescriptionId(root)} hidden>{threadDescription(rootPreview, earlier, shown)}</span>
  {#if earlier > 0}
    <span class="thread-earlier">{earlierRepliesLabel(earlier)}</span>
  {/if}
  {#each shown as reply (reply.id)}
    {@const preview = previewOf(reply.body)}
    <span class="thread-reply thread-reply-preview" class:reply-resolved={reply.status === 'resolved'}>
      <span class="reply-meta">
        <span class="reply-author" title={commentAuthor(reply).title}><AuthorName author={commentAuthor(reply)} /></span>
        {#if reply.status === 'resolved'}
          <span class="status-badge">resolved</span>
        {/if}
      </span>
      {#if preview}
        <span class="reply-body" dir="auto">{preview}</span>
      {:else}
        <span class="reply-body reply-empty">{EMPTY_REPLY}</span>
      {/if}
    </span>
  {/each}
{/snippet}

<!-- A reply in full, for a thread expanded in place (no anchor to open it at). -->
{#snippet fullReply(reply: Comment)}
  <div class="thread-reply" class:reply-resolved={reply.status === 'resolved'}>
    <div class="reply-meta">
      <span class="reply-author" title={commentAuthor(reply).title}><AuthorName author={commentAuthor(reply)} /></span>
      {#if reply.status === 'resolved'}
        <span class="status-badge">resolved</span>
      {/if}
    </div>
    {#if reply.body.trim()}
      <div class="reply-body" dir="auto">{reply.body}</div>
    {:else}
      <div class="reply-body reply-empty">{EMPTY_REPLY}</div>
    {/if}
  </div>
{/snippet}

<aside class="review-panel" aria-label="Review panel" use:panelFocus={{ name: 'review', close: () => reviewPanelOpen.set(false) }}>
  <div class="panel-body" bind:this={panelBodyEl}>
    {#if viewingOldRevision}
      <p class="old-revision-note">These are on the latest revision. Choosing one goes back to it.</p>
    {/if}
    <div class="panel-section">
      <div class="section-header">
        <span class="section-label hl-comment" title="Comments are highlighted like this">Comments</span>
        <span class="section-badge">{commentCount}</span>
        {#if resolvedThreads.length > 0}
          <button
            class="show-all-toggle"
            class:active={$showResolvedComments}
            aria-pressed={$showResolvedComments}
            onclick={() => showResolvedComments.update(v => !v)}
            aria-label={$showResolvedComments ? 'Hide resolved threads' : 'Show resolved threads'}
            title={$showResolvedComments ? 'Hide resolved' : 'Show resolved'}
          >{$showResolvedComments ? 'hide resolved' : 'show resolved'}</button>
        {/if}
      </div>
      {#if commentCount === 0 && resolvedThreads.length === 0}
        <p class="empty-state">No comments{#if !$doc?.read_only && !viewingOldRevision}. Select text to comment or suggest.{/if}</p>
      {:else if commentCount === 0 && !$showResolvedComments}
        <p class="empty-state">No open threads</p>
      {:else}
        {#each openThreads as { root, replies, replyComments } (root.id)}
          {@const shownReplies = previewReplies(replyComments, false)}
          {@const stale = staleThreadIds.has(root.id)}
          {@const canJump = !!root.anchor && !stale}
          {@const showExpanded = expandedThreadIds.has(root.id) && !canJump}
          {@const bodyPreview = previewOf(root.body)}
          <div class="thread-entry" data-thread-id={root.id} class:stale class:clickable={canJump} class:expandable={!canJump}>
            <button
              class="thread-jump"
              onclick={() => handleThreadClick(root)}
              type="button"
              aria-label="{canJump ? 'Open thread of' : 'Expand'} comment by {commentAuthor(root).label}{canJump ? replyCountLabel(replies) : ''}"
                aria-describedby={canJump ? threadDescriptionId(root) : undefined}
              aria-expanded={!canJump ? showExpanded : undefined}
            >
              {#if root.anchor}
                <div class="thread-excerpt" dir="auto">"{truncate(root.anchor.exact.replace(/^\n+|\n+$/g, ''), 60)}"</div>
              {/if}
              <div class="thread-meta">
                <span class="thread-author" title={commentAuthor(root).title}><AuthorName author={commentAuthor(root)} /></span>
                {#if replies > 0}
                  <span class="thread-replies">{replies} {replies === 1 ? 'reply' : 'replies'}</span>
                {/if}
              </div>
              {#if bodyPreview && !showExpanded}
                <div class="thread-body" dir="auto">{bodyPreview}</div>
              {/if}
              {#if canJump}
                {@render replyPreviews(root, bodyPreview, shownReplies)}
              {/if}
            </button>
            {#if showExpanded}
              <div class="thread-expanded">
                <div class="thread-full-body" dir="auto">{root.body}</div>
                {#each replyComments as reply (reply.id)}
                  {@render fullReply(reply)}
                {/each}
              </div>
            {/if}
            <div class="thread-actions">
              {#if commentRowErrors[root.id]}
                <span class="row-error" role="alert">{commentRowErrors[root.id]}</span>
              {/if}
              <button
                class="btn-resolve"
                disabled={resolving[root.id]}
                onclick={() => handleResolve(root)}
                type="button"
              >{resolving[root.id] ? 'Resolving…' : 'Resolve'}</button>
            </div>
          </div>
        {/each}
        {#if $showResolvedComments}
          {#each resolvedThreads as { root, replyComments } (root.id)}
            <!-- The resolved section counts and shows every reply, active or resolved, like its expanded view. -->
            {@const shownReplies = previewReplies(replyComments, true)}
            {@const replies = shownReplies.length}
            {@const stale = staleThreadIds.has(root.id)}
            {@const canJump = !!root.anchor && !stale}
            {@const showExpanded = expandedThreadIds.has(root.id) && !canJump}
            {@const bodyPreview = previewOf(root.body)}
            <div class="thread-entry dimmed" data-thread-id={root.id} class:stale class:clickable={canJump} class:expandable={!canJump}>
              <button
                class="thread-jump"
                onclick={() => handleThreadClick(root)}
                type="button"
                aria-label="{canJump ? 'Open thread of' : 'Expand'} resolved comment by {commentAuthor(root).label}{canJump ? replyCountLabel(replies) : ''}"
                aria-describedby={canJump ? threadDescriptionId(root) : undefined}
                aria-expanded={!canJump ? showExpanded : undefined}
              >
                {#if root.anchor}
                  <div class="thread-excerpt" dir="auto">"{truncate(root.anchor.exact.replace(/^\n+|\n+$/g, ''), 60)}"</div>
                {/if}
                <div class="thread-meta">
                  <span class="thread-author" title={commentAuthor(root).title}><AuthorName author={commentAuthor(root)} /></span>
                  <span class="status-badge">resolved</span>
                  {#if replies > 0}
                    <span class="thread-replies">{replies} {replies === 1 ? 'reply' : 'replies'}</span>
                  {/if}
                </div>
                {#if bodyPreview && !showExpanded}
                  <div class="thread-body" dir="auto">{bodyPreview}</div>
                {/if}
                {#if canJump}
                  {@render replyPreviews(root, bodyPreview, shownReplies)}
                {/if}
              </button>
              {#if showExpanded}
                <div class="thread-expanded">
                  <div class="thread-full-body" dir="auto">{root.body}</div>
                  {#each replyComments as reply (reply.id)}
                    {@render fullReply(reply)}
                  {/each}
                </div>
              {/if}
            </div>
          {/each}
        {/if}
      {/if}
    </div>

    <div class="panel-section">
      <div class="section-header">
        <span class="section-label hl-suggestion" title="Suggestions are highlighted like this">Suggestions</span>
        <span class="section-badge">{pendingCount}</span>
        {#if hasSuggestionHistory || $showSuggestionHistory}
          <button
            class="show-all-toggle"
            class:active={$showSuggestionHistory}
            aria-pressed={$showSuggestionHistory}
            onclick={() => showSuggestionHistory.update(v => !v)}
            aria-label={$showSuggestionHistory ? 'Show pending suggestions only' : 'Show all suggestions'}
            title={$showSuggestionHistory ? 'Show pending only' : 'Show all'}
          >{$showSuggestionHistory ? 'pending only' : 'show all'}</button>
        {/if}
      </div>

      {#if visibleSuggestions.length === 0}
        <p class="empty-state">{$showSuggestionHistory ? 'No suggestions' : 'No pending suggestions'}</p>
      {:else}
        <ul class="suggestion-list">
          {#each visibleSuggestions as s (s.id)}
            {@const section = sections.get(s.id) ?? null}
            {@const detached = detachedAnchor(s)}
            {@const canUndo = s.status === 'rejected' && !!$effectiveIdentity?.email && !!s.contributor_email && s.contributor_email.toLowerCase() === $effectiveIdentity.email.toLowerCase()}
            <li class="suggestion-item" class:dimmed={s.status === 'not_applicable'} data-suggestion-id={s.id}>
              <!-- Clicking the preview jumps too; keyboard users have the jump button. -->
              <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
              <div class="suggestion-card" onclick={e => onCardClick(e, s)}>
                <button
                  class="suggestion-jump"
                  onclick={() => jumpToSuggestion(s)}
                  aria-label="Jump to suggestion by {suggestionAuthor(s).label}{section ? `, in ${section}` : ''}{s.status === 'pending' ? '' : ` (${s.status.replace('_', ' ')})`}"
                >
                  {#if section}
                    <span class="suggestion-section">in {section}</span>
                  {/if}
                  <span class="suggestion-meta">
                    <span class="suggestion-author" title={suggestionAuthor(s).title}><AuthorName author={suggestionAuthor(s)} /></span>
                    <span class="suggestion-age" title={fullTimestamp(s.created_at)}>{formatAge(s.created_at)}</span>
                    {#if s.status !== 'pending'}
                      <span class="status-badge status-{s.status}">{s.status}</span>
                    {/if}
                  </span>
                </button>
                <SuggestionPreview suggestion={s} />
              </div>
              {#if s.status === 'pending'}
                <div class="suggestion-actions">
                  {#if rowErrors[s.id]}
                    <span class="row-error" role="alert" tabindex="-1">{rowErrors[s.id]}</span>
                  {/if}
                  <!-- Always rendered, so a state change while the panel is
                       open is announced; empty when attached or the row
                       error already says the same thing. -->
                  <span class="detached-note" role="status" aria-atomic="true">{detached && rowErrors[s.id] !== detached ? detached : ''}</span>
                  <button
                    class="btn-reject"
                    disabled={accepting[s.id] || rejecting[s.id]}
                    onclick={() => handleReject(s)}
                  >{rejecting[s.id] ? 'Rejecting…' : 'Reject'}</button>
                  {#if !detached}
                    <button
                      class="btn-accept"
                      disabled={accepting[s.id] || rejecting[s.id]}
                      onclick={() => handleAccept(s)}
                    >{accepting[s.id] ? 'Accepting…' : 'Accept'}</button>
                  {/if}
                </div>
              {:else if canUndo}
                <div class="suggestion-actions">
                  {#if rowErrors[s.id]}
                    <span class="row-error" role="alert" tabindex="-1">{rowErrors[s.id]}</span>
                  {/if}
                  <button
                    class="btn-accept"
                    disabled={undoing[s.id]}
                    onclick={() => handleUndo(s)}
                  >{undoing[s.id] ? 'Undoing…' : 'Undo'}</button>
                </div>
              {:else if rowErrors[s.id]}
                <div class="suggestion-actions">
                  <span class="row-error" role="alert" tabindex="-1">{rowErrors[s.id]}</span>
                </div>
              {/if}
            </li>
          {/each}
        </ul>
      {/if}
    </div>
  </div>
</aside>

<style>
  .review-panel {
    width: var(--sidebar-width);
    flex-shrink: 0;
    border-left: var(--border);
    background: var(--bg);
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  .panel-body {
    flex: 1;
    overflow-y: auto;
  }

  .panel-section {
    border-bottom: var(--border);
  }

  .section-header {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 10px 16px;
  }

  /* Legend: a sample of each highlight style as drawn in the document
     (see mark.comment-hl / mark.suggestion-hl in DocumentView). */
  /* The legend for the document's highlights: each label is drawn as
     its kind of highlighted text, since a bare swatch read as a blank bar. */
  .hl-comment,
  .hl-suggestion {
    padding: 0 2px;
    border-radius: 1px;
  }

  .hl-comment {
    background: var(--comment-bg);
    border-bottom: 2px solid var(--comment-border);
  }

  .hl-suggestion {
    background: var(--suggestion-hl-bg);
    border-bottom: 2px dashed var(--suggestion-hl-border);
  }

  .section-label {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    letter-spacing: 0.03em;
  }

  .section-badge {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
    background: var(--bg-raised);
    border: var(--border);
    border-radius: 10px;
    padding: 1px 7px;
    min-width: 20px;
    text-align: center;
  }

  /* Right-align the badge when no toggle follows it. When a toggle is present
     in the header, the toggle's margin-left: auto pushes it right instead. */
  .section-header .section-badge:last-child {
    margin-left: auto;
  }

  .old-revision-note {
    margin: 0;
    padding: 8px 16px;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    background: var(--bg-raised);
    border-bottom: var(--border);
  }

  .empty-state {
    padding: 2px 16px 12px;
    margin: 0;
    font-family: var(--font-body);
    font-size: var(--font-size-small);
    color: var(--ink-faint); /* text: 4.95:1 on --bg (--ink-ghost was 1.7:1) */
    font-style: italic;
  }

  /* Comments thread entries */

  .thread-entry {
    display: block;
    width: 100%;
    border: none;
    border-bottom: var(--border);
    background: none;
    /* start, not left: a dir="auto" body in a right-to-left script aligns right. */
    text-align: start;
    cursor: default;
    color: inherit;
  }

  .thread-entry:last-child {
    border-bottom: none;
  }

  .thread-entry.dimmed,
  .thread-entry.stale {
    opacity: 0.45;
  }

  .thread-jump {
    display: block;
    width: 100%;
    padding: 8px 16px 6px;
    border: none;
    background: none;
    text-align: start;
    cursor: default;
    color: inherit;
  }

  .thread-entry.clickable .thread-jump,
  .thread-entry.expandable .thread-jump {
    cursor: pointer;
  }

  .thread-entry.clickable .thread-jump:hover,
  .thread-entry.expandable .thread-jump:hover {
    background: var(--bg-raised);
  }

  .thread-entry.clickable .thread-jump:focus-visible,
  .thread-entry.expandable .thread-jump:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }

  .thread-expanded {
    padding: 0 16px 6px;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .thread-full-body {
    font-family: var(--font-body);
    font-size: var(--font-size-small);
    color: var(--ink-dim);
    white-space: pre-wrap;
    word-break: break-word;
  }

  .thread-reply {
    padding-top: 6px;
    border-top: var(--border);
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  /* Collapsed one-line reply previews inside an anchored thread's jump button. */
  .thread-reply-preview {
    margin-top: 4px;
  }

  .thread-reply-preview .reply-body {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .thread-reply.reply-resolved {
    opacity: 0.6;
  }

  /* Stands in for the replies a long thread's card leaves out. */
  .thread-earlier {
    display: block;
    margin-top: 4px;
    padding-top: 6px;
    border-top: var(--border);
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
  }

  .thread-earlier + .thread-reply-preview {
    border-top: none;
    padding-top: 2px;
  }

  .reply-body.reply-empty {
    color: var(--ink-faint);
    font-style: italic;
  }

  .reply-meta {
    display: flex;
    align-items: center;
    gap: 6px;
  }

  .reply-author {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    font-weight: 500;
  }

  .reply-body {
    font-family: var(--font-body);
    font-size: var(--font-size-small);
    color: var(--ink-dim);
    white-space: pre-wrap;
    word-break: break-word;
  }

  .thread-actions {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: 6px;
    padding: 0 16px 8px;
  }

  .btn-resolve {
    padding: 3px 10px;
    border: var(--border-strong);
    border-radius: 4px;
    background: none;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    cursor: pointer;
  }

  .btn-resolve:hover:not(:disabled) {
    background: var(--bg-sunken);
  }

  .btn-resolve:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .thread-excerpt {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
    margin-bottom: 4px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .thread-meta {
    display: flex;
    align-items: center;
    gap: 6px;
    margin-bottom: 2px;
  }

  .thread-author {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    font-weight: 500;
  }

  .thread-replies {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
  }

  .thread-body {
    font-family: var(--font-body);
    font-size: var(--font-size-small);
    color: var(--ink-dim);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  /* Suggestions list */

  .show-all-toggle {
    margin-left: auto;
    background: none;
    border: var(--border);
    border-radius: 4px;
    padding: 1px 7px;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
    cursor: pointer;
    white-space: nowrap;
  }

  .show-all-toggle:hover {
    color: var(--ink-dim);
    background: var(--bg-raised);
  }

  .show-all-toggle.active {
    color: var(--suggestion-icon);
    border-color: var(--suggestion-icon);
  }

  .suggestion-list {
    list-style: none;
    margin: 0;
    padding: 0;
  }

  .suggestion-item {
    border-top: var(--border);
  }

  .suggestion-item.dimmed {
    opacity: 0.45;
  }

  .suggestion-card {
    padding: 10px 16px;
    cursor: pointer;
    transition: background 0.1s;
  }

  .suggestion-card:hover {
    background: var(--bg-raised);
  }

  .suggestion-jump {
    display: flex;
    flex-direction: column;
    align-items: stretch;
    gap: 2px;
    width: 100%;
    margin-bottom: 6px;
    padding: 0;
    background: none;
    border: none;
    text-align: left;
    cursor: pointer;
  }

  .suggestion-jump:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  /* Like a comment row's quoted excerpt: where in the document, then who and when. */
  .suggestion-section {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .suggestion-meta {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
  }

  .suggestion-age {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
    white-space: nowrap;
    flex-shrink: 0;
  }

  /* In the narrow panel a long name gives way, so the age and status stay visible. */
  .suggestion-meta .suggestion-author {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .suggestion-meta .status-badge {
    flex-shrink: 0;
    white-space: nowrap;
  }

  .suggestion-author {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    font-weight: 500;
  }

  .status-badge {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
    text-transform: uppercase;
    letter-spacing: 0.04em;
    border-radius: 3px;
    padding: 1px 5px;
    border: var(--border);
  }

  .status-accepted {
    color: oklch(55% 0.12 145);
    border-color: oklch(55% 0.12 145 / 0.4);
  }

  .status-rejected {
    color: var(--ink-faint);
  }

  .status-not_applicable {
    color: var(--ink-ghost);
  }

  .suggestion-actions {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: 6px;
    padding: 0 16px 10px;
  }

  .row-error {
    font-size: var(--font-size-xs);
    color: var(--diff-del-text);
    margin-right: auto;
  }

  /* Focused when a refusal removes the button that had focus; same ring as
     buttons (app.css). */
  .row-error:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
    border-radius: 2px;
  }

  .detached-note {
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    margin-right: auto;
  }

  .btn-reject {
    padding: 3px 10px;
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
    padding: 3px 10px;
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

  .btn-accept:disabled,
  .btn-reject:disabled {
    opacity: 0.5;
    cursor: default;
  }

  @media (max-width: 600px) {
    .review-panel {
      position: fixed;
      top: var(--topbar-height);
      right: 0;
      bottom: 0;
      width: min(300px, 100vw);
      z-index: 150;
      box-shadow: -4px 0 24px rgba(0, 0, 0, 0.15);
    }
  }
</style>
