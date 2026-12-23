<script lang="ts">
  import { tick, untrack } from 'svelte';
  import { revisions, viewMode, selectedRevision, sidebarOpen, diffRevisions, diffPickCount, doc, contributors, editMode, pushToast } from '../lib/stores';
  import { viewRevision } from '../lib/revisionView';
  import { contributorLabel } from '../lib/contributor';
  import AuthorName from './AuthorName.svelte';
  import { chronologicalOrder, firstParent } from '../lib/diffOrder';
  import { closeDrawerAfterPick, formatRevisionTime, fullTimestamp, nextComparePicks } from '../lib/revisionList';
  import { panelFocus } from '../lib/panelFocus';

  let diffSelections = $state<string[]>([]);

  let orderedDiffSelections = $derived(
    diffSelections.length === 2
      ? chronologicalOrder(diffSelections[0], diffSelections[1], $revisions)
      : null
  );

  // Diff mode can also be entered from outside the sidebar (e.g. the sync
  // conflict action in TopBar), and the sidebar remounts when reopened. Keep
  // the local picks in step with any pair set on the store. Only complete
  // pairs are mirrored to `diffRevisions`; a single pick lives here alone, so
  // it is lost if the sidebar remounts mid-pick.
  $effect.pre(() => {
    const dr = $diffRevisions;
    if (!dr) return;
    const picks = untrack(() => diffSelections);
    if (picks.length !== 2 || !picks.includes(dr[0]) || !picks.includes(dr[1])) {
      diffSelections = [dr[0], dr[1]];
    }
  });

  // The cleanup also runs before every re-run, not just on unmount; that's
  // harmless because set(n) follows in the same flush. Keep it as a cleanup:
  // it's what resets the count when the sidebar unmounts mid-pick.
  $effect(() => {
    diffPickCount.set(diffSelections.length);
    return () => diffPickCount.set(0);
  });

  // Drop picks whenever compare mode ends, however it ends, so a stale single
  // pick can't reappear the next time diff mode is entered without a pair.
  $effect.pre(() => {
    if ($viewMode !== 'diff') diffSelections = [];
  });

  // viewRevision() stores a HEAD selection as null, so resolve it back to HEAD
  // for aria-current. The visual `selected` style is for one revision being shown,
  // which is HEAD only if a link names it.
  let viewedRev = $derived($selectedRevision ?? $doc?.head ?? null);

  let canCompare = $derived($revisions.length >= 2);

  function compareTag(revId: string): string | null {
    if (orderedDiffSelections) {
      if (revId === orderedDiffSelections[0]) return 'from';
      if (revId === orderedDiffSelections[1]) return 'to';
      return null;
    }
    return diffSelections.includes(revId) ? 'picked' : null;
  }

  function startCompare() {
    if (!canCompare) return;
    viewMode.set('diff');
    const selectedIsCurrentDoc = $selectedRevision != null && $revisions.some(r => r.rev_id === $selectedRevision);
    const current = (selectedIsCurrentDoc ? $selectedRevision : null) ?? $doc?.head ?? null;
    const parent = current ? firstParent(current, $revisions) : null;
    if (current && parent) {
      diffSelections = [current, parent];
      diffRevisions.set(chronologicalOrder(current, parent, $revisions));
    } else {
      diffSelections = [];
      diffRevisions.set(null);
    }
  }

  function backToDoc() {
    viewMode.set('doc');
    diffSelections = [];
    diffRevisions.set(null);
  }

  // The drawer unmounts when closed; reopening it mounts a new instance.
  let mounted = true;
  $effect(() => () => {
    mounted = false;
  });

  // Compare keeps the drawer open: picking a pair takes two taps.
  async function revealDocument() {
    if (!window.matchMedia('(max-width: 600px)').matches) return;
    await tick();
    // The reader may have entered Compare while the revision was loading.
    if ($viewMode === 'diff' || !mounted) return;
    closeDrawerAfterPick({
      narrow: true,
      stripButton: document.querySelector<HTMLElement>('.revision-strip .strip-btn'),
      close: () => sidebarOpen.set(false),
    });
  }

  async function handleClick(revId: string) {
    if ($viewMode === 'diff') {
      diffSelections = nextComparePicks(diffSelections, revId);
      if (diffSelections.length === 2) {
        diffRevisions.set(chronologicalOrder(diffSelections[0], diffSelections[1], $revisions));
      } else {
        diffRevisions.set(null);
      }
    } else {
      // The editor works on HEAD; swapping the rendered content underneath it
      // would leave the editor, doc content, and selection out of step.
      if ($editMode) {
        pushToast('Leave edit mode to view older revisions');
        return;
      }
      // Clicking the selected revision again returns to HEAD.
      try {
        // Only for a pick that took effect, while this drawer is still the
        // open one: a superseded request mustn't close a reopened drawer.
        if (await viewRevision($selectedRevision === revId ? null : revId) && mounted) revealDocument();
      } catch (e) {
        console.error('Failed to load revision:', e);
        pushToast(`Couldn't load revision ${revId.slice(0, 8)}`);
      }
    }
  }
</script>

<aside class="sidebar" aria-label="History" use:panelFocus={{ name: 'history', close: () => sidebarOpen.set(false) }}>
  <div class="sidebar-header">
    <span class="sidebar-title">Revisions</span>
    <span class="sidebar-count">{$revisions.length}</span>
  </div>

  <div class="sidebar-actions">
    {#if $viewMode === 'doc'}
      <button
        class="sidebar-btn"
        onclick={startCompare}
        disabled={!canCompare}
        title={canCompare ? 'Compare two revisions' : 'Needs at least two revisions to compare'}
      >compare</button>
    {:else}
      <button class="sidebar-btn" onclick={backToDoc}>back to doc</button>
    {/if}
  </div>

  {#if $viewMode === 'diff'}
    <div class="diff-hint" role="status">
      {#if orderedDiffSelections}
        Comparing from <strong>{orderedDiffSelections[0].slice(0, 8)}</strong> to <strong>{orderedDiffSelections[1].slice(0, 8)}</strong>.
        Click another revision to start over.
      {:else if diffSelections.length === 1}
        Pick the second revision (older is &ldquo;from&rdquo;)
      {:else}
        Pick the first revision
      {/if}
    </div>
  {/if}

  <div class="revision-list">
    {#each $revisions as rev (rev.rev_id)}
      {@const author = contributorLabel(rev.contributor, $contributors)}
      {@const tag = $viewMode === 'diff' ? compareTag(rev.rev_id) : null}
      <button
        class="revision-item"
        class:selected={$viewMode === 'doc' && $selectedRevision === rev.rev_id}
        class:diff-selected={tag !== null}
        title={`${rev.message ?? '(no message)'}\n${fullTimestamp(rev.created_at)}`}
        aria-pressed={$viewMode === 'diff' ? tag !== null : undefined}
        aria-current={$viewMode === 'doc' && viewedRev === rev.rev_id ? 'true' : undefined}
        onclick={() => handleClick(rev.rev_id)}
      >
        <div class="rev-top">
          <span class="rev-message">{rev.message ?? '(no message)'}</span>
          <span class="rev-time">{formatRevisionTime(rev.created_at)}</span>
        </div>
        <div class="rev-meta">
          <span class="rev-author" title={author.title}><AuthorName {author} /></span>
          <code class="rev-hash">{rev.rev_id.slice(0, 8)}</code>
          {#if rev.rev_id === $doc?.head}
            <span class="rev-tag rev-tag-current">current</span>
          {/if}
          {#if tag}
            <span class="rev-tag rev-tag-pick">{tag}</span>
          {/if}
        </div>
      </button>
    {/each}
  </div>
</aside>

<style>
  .sidebar {
    width: var(--sidebar-width);
    flex-shrink: 0;
    border-left: var(--border);
    background: var(--bg);
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  /* Same treatment as the section headers in ReviewPanel ("Comments 1"). */
  .sidebar-header {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 10px 16px;
    border-bottom: var(--border);
  }

  .sidebar-title {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    letter-spacing: 0.03em;
  }

  .sidebar-count {
    margin-left: auto;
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

  .sidebar-actions {
    padding: 8px 16px;
    border-bottom: var(--border);
    display: flex;
    gap: 8px;
  }

  .sidebar-btn {
    flex: 1;
    text-align: center;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    padding: 4px 10px;
    border: var(--border-strong);
    background: var(--bg);
    color: var(--ink-dim);
    border-radius: 3px;
    cursor: pointer;
    letter-spacing: 0.02em;
    transition: all 0.15s;
  }

  .sidebar-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  @media (hover: hover) {
    .sidebar-btn:hover:not(:disabled) {
      background: var(--bg-raised);
      color: var(--ink);
      border-color: var(--accent-dim);
    }
  }

  .diff-hint {
    padding: 8px 14px;
    font-size: var(--font-size-xs);
    color: var(--accent);
    background: var(--accent-bg);
    border-bottom: var(--border);
  }

  .revision-list {
    flex: 1;
    overflow-y: auto;
  }

  .revision-item {
    display: block;
    width: 100%;
    text-align: left;
    padding: 10px 16px;
    border: none;
    border-bottom: var(--border);
    background: none;
    cursor: pointer;
    font-family: inherit;
    position: relative;
    transition: background 0.1s;
  }

  @media (hover: hover) {
    .revision-item:hover {
      background: var(--accent-bg);
    }
  }

  /* Inset so the scrolling list doesn't clip the ring's left and right
     edges on these full-width rows. */
  .revision-item:focus-visible {
    outline-offset: -2px;
  }

  .revision-item.selected,
  .revision-item.diff-selected {
    background: var(--accent-bg-strong);
    border-left: 3px solid var(--accent);
    padding-left: 11px;
  }

  .rev-top {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 8px;
    margin-bottom: 2px;
  }

  .rev-message {
    flex: 1;
    min-width: 0;
    font-size: var(--font-size-small);
    color: var(--ink);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .rev-time {
    flex-shrink: 0;
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
    white-space: nowrap;
  }

  .rev-meta {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
  }

  .rev-author {
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }

  .rev-hash {
    flex-shrink: 0;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
  }

  .rev-tag {
    flex-shrink: 0;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    line-height: 1;
    padding: 2px 5px;
    border-radius: 3px;
    letter-spacing: 0.02em;
  }

  .rev-tag-current {
    color: var(--ink-dim);
    border: var(--border-strong);
  }

  .rev-tag-pick {
    color: var(--bg);
    background: var(--accent);
    margin-left: auto;
  }

  @media (max-width: 600px) {
    .sidebar {
      position: fixed;
      top: var(--topbar-height);
      right: 0;
      bottom: 0;
      width: min(300px, 100vw);
      z-index: 150;
      box-shadow: -4px 0 24px rgba(0, 0, 0, 0.15);
    }
  }

  @media (pointer: coarse) {
    .sidebar-btn {
      min-height: 44px;
    }

    .revision-item {
      min-height: 44px;
    }
  }
</style>
