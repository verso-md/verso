<script lang="ts">
  import { doc, imageRevision, revisions, selectedRevision, comments, suggestions } from '../lib/stores';
  import { fixedRevisionView, liveDocument, viewRevision } from '../lib/revisionView';
  import { canonicalize } from '../lib/canon';
  import { hasImages, OLD_DIAGRAM_IMAGES_NOTICE, OLD_IMAGES_NOTICE } from '../lib/oldImages';
  // Same formatter as the history rows, so both show the same date.
  import { formatRevisionTime, fullTimestamp } from '../lib/revisionList';

  let view = $derived(fixedRevisionView($selectedRevision, $revisions));
  // formatRevisionTime echoes unparseable input; show no date instead.
  let date = $derived(
    view?.revision && !Number.isNaN(Date.parse(view.revision.created_at))
      ? formatRevisionTime(view.revision.created_at)
      : ''
  );
  let isHead = $derived(view !== null && view.revId === $doc?.head);
  // How it compares with the latest text. A revision that was fetched but not merged
  // isn't in the list, and may be the newer one.
  let status = $derived.by(() => {
    if (!view || !$doc) return '';
    if (!isHead) return view.revision ? 'There is a newer revision.' : 'This isn’t the latest revision.';
    // The file can differ from its revision in line endings and the like.
    const uncommitted = $liveDocument !== null && canonicalize($liveDocument.content) !== canonicalize($doc.content);
    return uncommitted ? 'There are newer, uncommitted changes.' : 'This is the latest revision.';
  });
  // On its own, as every live update replaces `$doc` but not this text: it is parsed once.
  let shownText = $derived($doc?.content ?? '');
  let imagesNotice = $derived.by(() => {
    if (view === null) return '';
    // Also in HEAD: the files on disk can have uncommitted changes.
    if ($imageRevision !== null) return hasImages(shownText, 'inDiagrams') ? OLD_DIAGRAM_IMAGES_NOTICE : '';
    return !isHead && hasImages(shownText) ? OLD_IMAGES_NOTICE : '';
  });
  // Comments and suggestions are hidden while one revision is shown (their
  // anchors point into the latest text); say so only when there are some to miss.
  let hasReviewItems = $derived(
    $comments.some(c => c.status === 'active') || $suggestions.some(s => s.status === 'pending')
  );
</script>

{#if view}
  <div class="revision-strip" role="status">
    <span class="strip-text">
      <span class="strip-label">Viewing</span>
      <code class="strip-hash">{view.revId.slice(0, 8)}</code>
      {#if view.revision}
        <span class="strip-sep" aria-hidden="true">·</span>
        <span class="strip-message">{view.revision.message ?? '(no message)'}</span>
        {#if date}
          <span class="strip-sep" aria-hidden="true">·</span>
          <span class="strip-date" title={view.revision ? fullTimestamp(view.revision.created_at) : undefined}>{date}</span>
        {/if}
      {/if}
      <span class="strip-note">
        <span class="strip-status">{status}</span>
        {#if imagesNotice}{imagesNotice}{/if}
        {#if hasReviewItems}Go back to latest for comments and suggestions.{/if}
      </span>
    </span>
    <button class="strip-btn" type="button" onclick={() => viewRevision(null)}>
      Back to latest
    </button>
  </div>
{/if}

<style>
  .revision-strip {
    position: sticky;
    top: 0;
    z-index: 5; /* above document text; below CommentTooltip (20) and popovers (160) */
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 4px 12px;
    padding: 6px 16px;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    background: var(--bg-raised);
    border-bottom: var(--border);
  }

  /* Wraps rather than clips, so the label, ID, and date stay readable even
     when side panels squeeze the document column. */
  .strip-text {
    flex: 1 1 12em;
    min-width: 0;
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 2px 6px;
  }

  .strip-label {
    color: var(--ink-faint);
  }

  .strip-hash {
    font-family: inherit;
    color: var(--ink);
  }

  .strip-sep {
    color: var(--ink-ghost);
  }

  .strip-message {
    min-width: 0;
    overflow-wrap: anywhere;
  }

  .strip-date {
    white-space: nowrap;
    color: var(--ink-faint);
  }

  .strip-note {
    flex-basis: 100%;
    color: var(--ink-faint);
  }

  .strip-status {
    color: var(--ink-dim);
  }

  .strip-btn {
    flex-shrink: 0;
    font-family: inherit;
    font-size: inherit;
    color: var(--ink-dim);
    background: transparent;
    border: var(--border-strong);
    border-radius: 3px;
    padding: 2px 8px;
    cursor: pointer;
    white-space: nowrap;
  }

  .strip-btn:hover {
    color: var(--ink);
    background: var(--bg-sunken);
  }
</style>
