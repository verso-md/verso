<script lang="ts">
  import type { DaemonDocument } from '../lib/daemonApi';
  import { reviewCounts, syncStatusOf, timeAgo } from '../lib/liveDocuments';
  import { docBase } from '../lib/api';

  // `showSync`: whether the server syncs documents, so has a status to show.
  let { docs, showSync }: { docs: DaemonDocument[]; showSync: boolean } = $props();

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

{#if docs.length === 0}
  <p class="empty-state">No documents yet. Open one with <code>verso open &lt;file.md&gt;</code>.</p>
{:else}
  <ul class="doc-list">
    {#each docs as d (d.id)}
      {@const sync = showSync ? syncStatusOf(d) : null}
      <li>
        <a href={docBase(d.id)} class="doc-link">
          <span class="line">
            <span class="title">{d.title}</span>
            {#if d.lastActivityAt}
              <time class="meta" datetime={d.lastActivityAt} title={new Date(d.lastActivityAt).toLocaleString()}>
                {timeAgo(d.lastActivityAt, now)}
              </time>
            {/if}
          </span>
          <span class="line">
            <span class="meta path" title={d.path}>{d.displayPath}</span>
            <span class="facts">
              {#each reviewCounts(d) as count}
                <span class="meta">{count}</span>
              {/each}
              {#if sync}
                <span class="meta sync {sync.kind}" title={sync.detail}>{sync.label}</span>
              {/if}
            </span>
          </span>
        </a>
      </li>
    {/each}
  </ul>
{/if}

<style>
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

  .doc-link {
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: 10px 12px;
    border-radius: 4px;
    text-decoration: none;
    transition: background 0.12s;
  }

  @media (hover: hover) {
    .doc-link:hover {
      background: var(--bg-raised);
    }
  }

  .doc-link:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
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

  @media (max-width: 600px) {
    /* The path gets a line of its own. */
    .line:last-child {
      flex-direction: column;
      align-items: stretch;
    }
  }
</style>
