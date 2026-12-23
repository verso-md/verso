<script lang="ts">
  import { MAX_OPEN_ITEMS, type OpenItem } from '../lib/daemonApi';
  import { openItemHref, timeAgo } from '../lib/liveDocuments';

  // Unresolved comments and pending suggestions, newest first.
  let { items }: { items: OpenItem[] } = $props();

  let now = $state(Date.now());
  $effect(() => {
    void items;
    const update = () => { now = Date.now(); };
    update();
    const timer = setInterval(update, 60_000);
    return () => clearInterval(timer);
  });

  function kindOf(item: OpenItem): string {
    if (item.__typename === 'SuggestionActivity') return 'suggested in';
    return item.isReply ? 'replied in' : 'commented in';
  }

  /** What to show of a suggestion that only deletes, or of a blank comment. */
  const emptyText = (item: OpenItem) => (item.__typename === 'SuggestionActivity' ? '(delete text)' : '(empty)');
</script>

{#if items.length === 0}
  <p class="empty-state">No unresolved comments or pending suggestions.</p>
{:else}
  <ul class="items">
    {#each items as item (`${item.documentId} ${item.id}`)}
      <li>
        <a href={openItemHref(item)} class="item">
          {#if item.snippet.trim()}
            <span class="snippet" dir="auto">{item.snippet}</span>
          {:else}
            <span class="snippet empty">{emptyText(item)}</span>
          {/if}
          <span class="facts">
            <span class="where">{item.author} {kindOf(item)} {item.documentTitle}</span>
            <time datetime={item.createdAt} title={new Date(item.createdAt).toLocaleString()}>{timeAgo(item.createdAt, now)}</time>
          </span>
        </a>
      </li>
    {/each}
  </ul>
  {#if items.length >= MAX_OPEN_ITEMS}
    <p class="more">Only the latest {MAX_OPEN_ITEMS} are shown.</p>
  {/if}
{/if}

<style>
  .empty-state {
    font-family: var(--font-body);
    font-size: var(--font-size-body);
    color: var(--ink-dim);
    margin: 0;
    padding: 0 12px;
  }

  .items {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .item {
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: 10px 12px;
    border-radius: 4px;
    text-decoration: none;
    transition: background 0.12s;
  }

  @media (hover: hover) {
    .item:hover {
      background: var(--bg-raised);
    }
  }

  .item:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  .snippet {
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    overflow: hidden;
    overflow-wrap: anywhere;
    font-family: var(--font-body);
    font-size: var(--font-size-body);
    color: var(--ink);
  }

  .snippet.empty {
    color: var(--ink-dim);
    font-style: italic;
  }

  .facts,
  .more {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
  }

  .facts {
    display: flex;
    justify-content: space-between;
    gap: 16px;
  }

  .where {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  time {
    flex-shrink: 0;
    white-space: nowrap;
  }

  .more {
    margin: 12px 0 0;
    padding: 0 12px;
  }
</style>
