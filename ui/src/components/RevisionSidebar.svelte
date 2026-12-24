<script lang="ts">
  import { tick, untrack } from 'svelte';
  import { revisions, viewMode, selectedRevision, sidebarOpen, diffRevisions, diffPickCount, doc, contributors, editMode, pushToast } from '../lib/stores';
  import { viewRevision } from '../lib/revisionView';
  import { contributorLabel } from '../lib/contributor';
  import AuthorName from './AuthorName.svelte';
  import { chronologicalOrder, firstParent } from '../lib/diffOrder';
  import { closeDrawerAfterPick, formatRevisionTime, fullTimestamp, nextComparePicks } from '../lib/revisionList';
  import { panelFocus } from '../lib/panelFocus';
  import { BASE } from '../lib/api';
  import { addressOfRevision } from '../lib/revisionAddress';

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

  // A local page's address can't be shared.
  const canCopyLinks = BASE !== '';
  let copiedRev = $state<string | null>(null);
  let copiedTimeout: ReturnType<typeof setTimeout> | undefined;
  // Couldn't be put on the clipboard: its link is shown, to copy by hand.
  let uncopiedRev = $state<string | null>(null);
  let linkField = $state<HTMLInputElement | null>(null);
  $effect(() => () => clearTimeout(copiedTimeout));

  async function copyLink(revId: string) {
    copiedRev = null;
    uncopiedRev = null;
    try {
      await navigator.clipboard.writeText(addressOfRevision(BASE, revId));
    } catch {
      // Refused, or not there at all: a page needs https for it.
      uncopiedRev = revId;
      // Here rather than when the field appears: it does so again if the list is reloaded.
      await tick();
      linkField?.focus();
      linkField?.select();
      return;
    }
    copiedRev = revId;
    clearTimeout(copiedTimeout);
    copiedTimeout = setTimeout(() => { copiedRev = null; }, 2000);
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
      <div
        class="revision-row"
        class:selected={$viewMode === 'doc' && $selectedRevision === rev.rev_id}
        class:diff-selected={tag !== null}
      >
        <button
          class="revision-item"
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
        {#if canCopyLinks}
          {@const copied = copiedRev === rev.rev_id}
          <button
            class="rev-copy"
            class:copied
            aria-label={`Copy link to this revision, ${rev.rev_id.slice(0, 8)}`}
            title={copied ? 'Link copied' : 'Copy link to this revision'}
            onclick={() => copyLink(rev.rev_id)}
          >
            <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
              {#if copied}
                <polyline points="3,8 6.5,11.5 13,5"/>
              {:else}
                <path d="M6.5 9.5a3.5 3.5 0 0 0 5 0l2-2a3.5 3.5 0 0 0-5-5L7.5 3.5"/><path d="M9.5 6.5a3.5 3.5 0 0 0-5 0l-2 2a3.5 3.5 0 0 0 5 5l1-1"/>
              {/if}
            </svg>
          </button>
          {#if uncopiedRev === rev.rev_id}
            <div class="rev-link">
              <p class="rev-link-error" role="alert">Couldn't copy. Select the link below and copy it.</p>
              <!-- At a click: one can put a caret in place of a selection made on focus. -->
              <input
                class="rev-link-url"
                aria-label="Link to this revision"
                readonly
                value={addressOfRevision(BASE, rev.rev_id)}
                bind:this={linkField}
                onclick={e => e.currentTarget.select()}
              />
            </div>
          {/if}
        {/if}
      </div>
    {/each}
  </div>
  <!-- Always there, so that its change is announced. -->
  <span class="sr-only" role="status">{copiedRev ? `Link to revision ${copiedRev.slice(0, 8)} copied` : ''}</span>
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

  .revision-row {
    display: flex;
    flex-wrap: wrap;
    border-bottom: var(--border);
  }

  .revision-item {
    flex: 1;
    min-width: 0;
    text-align: left;
    padding: 10px 16px;
    border: none;
    background: none;
    cursor: pointer;
    font-family: inherit;
    position: relative;
    transition: background 0.1s;
  }

  @media (hover: hover) {
    .revision-row:not(.selected, .diff-selected) > .revision-item:hover {
      background: var(--accent-bg);
    }
  }

  /* Inset so the scrolling list doesn't clip the ring's left and right
     edges on these full-width rows. */
  .revision-item:focus-visible {
    outline-offset: -2px;
  }

  .revision-row.selected,
  .revision-row.diff-selected {
    background: var(--accent-bg-strong);
    border-left: 3px solid var(--accent);
  }

  .selected > :is(.revision-item, .rev-link),
  .diff-selected > :is(.revision-item, .rev-link) {
    padding-left: 11px;
  }

  /* As tall as the row, in place of its right padding. */
  .rev-copy {
    flex-shrink: 0;
    display: flex;
    align-items: center;
    justify-content: center;
    width: 32px;
    border: none;
    background: none;
    color: var(--ink-faint);
    cursor: pointer;
  }

  .rev-copy svg {
    width: 14px;
    height: 14px;
  }

  .rev-copy.copied {
    color: var(--accent);
  }

  .revision-item:not(:last-child) {
    padding-right: 4px;
  }

  @media (hover: hover) {
    .rev-copy:hover {
      background: var(--accent-bg);
    }

    .rev-copy:hover:not(.copied) {
      color: var(--ink);
    }
  }

  .rev-copy:focus-visible {
    outline-offset: -2px;
  }

  .rev-link {
    flex-basis: 100%;
    padding: 0 16px 10px;
  }

  .rev-link-error {
    margin-bottom: 4px;
    font-size: var(--font-size-xs);
    color: var(--ink);
  }

  .rev-link-url {
    width: 100%;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    background: var(--bg);
    color: var(--ink);
    border: var(--border-strong);
    border-radius: 3px;
    padding: 6px 8px;
  }

  /* The same ring as buttons (app.css). */
  .rev-link-url:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }

  .sr-only {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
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

    .rev-copy {
      width: 44px;
    }
  }
</style>
