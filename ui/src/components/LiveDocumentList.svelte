<script lang="ts">
  import type { DaemonDocument } from '../lib/daemonApi';
  import { reviewCounts, syncStatusOf, timeAgo, type DocList, type DocSyncStatus } from '../lib/liveDocuments';
  import { docBase } from '../lib/api';
  import DocumentControls from './DocumentControls.svelte';

  // `docs`: those of `list`. `showSync`: whether the server syncs documents, so
  // has a status to show. `showControls`: whether it can change its list.
  // `hasOthers`: when `docs` is empty, whether another list has documents.
  let { docs, list, hasOthers, showSync, showControls }: {
    docs: DaemonDocument[];
    list: DocList;
    hasOthers: boolean;
    showSync: boolean;
    showControls: boolean;
  } = $props();

  /** Whether to say in full what the reader has to do. */
  const needsAction = (sync: DocSyncStatus) => sync.kind === 'conflict' || sync.kind === 'remote-ahead';

  // Also true without a remote, and while syncing is paused.
  const PINNED = 'Whenever it can sync, it does so as soon as either side changes, however long ago you used it';

  // The document whose controls are open. They always are where a document
  // can't be opened: there is nothing else to do with it.
  let openId = $state<string | null>(null);
  const isGone = (d: DaemonDocument) => d.state === 'MISSING';

  let container: HTMLElement | null = $state(null);
  /** A document left the list, with the button that had focus. */
  const onLeave = () => container?.focus({ preventScroll: true });

  let now = $state(Date.now());

  // "5 min ago" gets old by itself, and a change should be measured from now.
  $effect(() => {
    void docs;
    const update = () => { now = Date.now(); };
    update();
    const timer = setInterval(update, 60_000);
    return () => clearInterval(timer);
  });
</script>

{#snippet row(d: DaemonDocument, sync: DocSyncStatus | null)}
  <span class="line">
    <span class="title">{d.title}</span>
    {#if d.lastActivityAt}
      <time class="meta" datetime={d.lastActivityAt} title={new Date(d.lastActivityAt).toLocaleString()}>
        {timeAgo(d.lastActivityAt, now)}
      </time>
    {/if}
  </span>
  <span class="line below">
    <span class="meta path" title={d.path}>{d.displayPath}</span>
    <span class="facts">
      {#if d.pinnedByConfig && showSync}
        <span class="meta" title="{PINNED}. Set by [daemon] pinned in verso's config.toml">pinned by config</span>
      {:else if d.pinned && showSync}
        <span class="meta" title={PINNED}>pinned</span>
      {/if}
      {#if isGone(d) && list !== 'missing'}
        <span class="meta">not found</span>
      {/if}
      {#each reviewCounts(d) as count}
        <span class="meta">{count}</span>
      {/each}
      {#if sync}
        <span class="meta sync {sync.kind}" title={sync.detail}>{sync.label}</span>
      {/if}
    </span>
  </span>
  {#if sync && needsAction(sync)}
    <span class="meta detail" id="sync-{d.id}">{sync.detail}</span>
  {/if}
{/snippet}

<div class="documents" bind:this={container} tabindex="-1">
{#if docs.length === 0}
  <p class="empty-state">
    {#if list === 'archived'}No archived documents.
    {:else if list === 'missing'}Every document is where it was last seen.
    {:else if hasOthers}All your documents are archived or not found.
    {:else}No documents yet. Open one with <code>verso open &lt;file.md&gt;</code>.{/if}
  </p>
{:else}
  <ul class="doc-list">
    {#each docs as d (d.id)}
      {@const sync = showSync ? syncStatusOf(d) : null}
      {@const isOpen = showControls && (openId === d.id || isGone(d))}
      <li class="doc-item">
        <div class="doc-row">
          {#if isGone(d)}
            <div class="doc-link gone">{@render row(d, sync)}</div>
          {:else}
            <a href={docBase(d.id)} class="doc-link" aria-describedby={sync ? `sync-${d.id}` : undefined}>{@render row(d, sync)}</a>
            {#if showControls}
              <button
                type="button"
                class="more"
                aria-expanded={isOpen}
                aria-label="Controls for {d.title}"
                title="Pin, pause, archive or forget"
                onclick={() => { openId = openId === d.id ? null : d.id; }}
              >⋯</button>
            {/if}
          {/if}
        </div>
        {#if isOpen}
          <DocumentControls {d} {showSync} {onLeave} />
        {/if}
        {#if sync && !needsAction(sync)}
          <span class="sr-only" id="sync-{d.id}">{sync.detail}</span>
        {/if}
      </li>
    {/each}
  </ul>
{/if}
</div>

<style>
  .documents:focus {
    outline: none;
  }

  .empty-state {
    font-family: var(--font-body);
    font-size: var(--font-size-body);
    color: var(--ink-dim);
    margin: 0;
  }

  .empty-state code {
    font-family: var(--font-mono);
    font-size: var(--font-size-small);
  }

  .doc-list {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .doc-item {
    position: relative; /* Keeps .sr-only text from adding to the page's height. */
  }

  .doc-row {
    display: flex;
    align-items: center;
  }

  .more {
    flex-shrink: 0;
    width: 32px;
    height: 32px;
    padding: 0;
    border: none;
    border-radius: 4px;
    background: none;
    color: var(--ink-faint);
    font-family: var(--font-mono);
    font-size: var(--font-size-small);
    cursor: pointer;
  }

  .more:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }

  .doc-link {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: 10px 12px;
    border-radius: 4px;
    text-decoration: none;
    transition: background 0.12s;
  }

  @media (hover: hover) {
    a.doc-link:hover {
      background: var(--bg-raised);
    }

    .more:hover {
      background: var(--bg-raised);
      color: var(--ink);
    }
  }

  .doc-link:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  @media (pointer: coarse) {
    .more {
      width: 44px;
      height: 44px;
    }
  }

  .gone .title {
    color: var(--ink-dim);
  }

  .line {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 2px 16px;
  }

  .title {
    font-family: var(--font-body);
    font-size: var(--font-size-body);
    color: var(--ink);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }

  .meta {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
    white-space: nowrap;
    flex-shrink: 0;
  }

  .path {
    overflow: hidden;
    text-overflow: ellipsis;
    flex-shrink: 1;
    min-width: 0;
  }

  .detail {
    white-space: normal;
    overflow-wrap: anywhere;
  }

  .facts {
    display: flex;
    flex-shrink: 0;
    gap: 16px;
  }

  /* The two that wait for the reader to do something. */
  .sync.remote-ahead {
    color: var(--accent-on-tint);
  }

  .sync.conflict {
    color: var(--diff-del-text);
  }

  .sr-only {
    position: absolute;
    width: 1px;
    height: 1px;
    margin: -1px;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }

  @media (max-width: 600px) {
    /* The path gets a line of its own. */
    .line.below {
      flex-direction: column;
      align-items: stretch;
    }

    .facts {
      flex-wrap: wrap;
      gap: 2px 16px;
    }
  }
</style>
