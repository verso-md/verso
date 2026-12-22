<script lang="ts">
  import { doc, revisions, selectedRevision, comments, suggestions } from '../lib/stores';
  import { oldRevisionView, viewRevision } from '../lib/revisionView';
  // Same formatter as the history rows, so both show the same date.
  import { formatRevisionTime, fullTimestamp } from '../lib/revisionList';

  let view = $derived(oldRevisionView($selectedRevision, $doc?.head, $revisions));
  // formatRevisionTime echoes unparseable input; show no date instead.
  let date = $derived(
    view?.revision && !Number.isNaN(Date.parse(view.revision.created_at))
      ? formatRevisionTime(view.revision.created_at)
      : ''
  );
  // Comments and suggestions are hidden on older revisions (their anchors
  // point into the latest text); say so only when there are some to miss.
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
      {#if hasReviewItems}
        <span class="strip-note">Comments and suggestions are shown on the latest revision.</span>
      {/if}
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
