<script lang="ts">
  import { loadRecentDocs, type RecentEntry } from '../lib/recentDocs';
  import { getWorkspaceDocs, UnreadableReplyError } from '../lib/api';
  import { signedOutOf, workspaceDocs } from '../lib/stores';
  import { docHref, docFilePath } from '../lib/localNav';
  import { IS_VSO_PUB, landingUrl, showHomeIntro } from '../lib/vsoPub';

  // Local: the documents `verso serve` is serving. Hosted: recently visited.
  let { local = false }: { local?: boolean } = $props();

  let entries: RecentEntry[] = $state([]);
  let localState = $state<'loading' | 'ready' | 'error' | 'unreadable'>('loading');

  $effect(() => {
    if (!local) {
      entries = loadRecentDocs(window.location.origin);
      return;
    }
    getWorkspaceDocs()
      .then(docs => {
        // One document has nothing to list: show it.
        if (docs.length <= 1) {
          window.location.replace(docs.length === 1 ? docHref(docs[0]) : '/');
          return;
        }
        workspaceDocs.set(docs);
        localState = 'ready';
      })
      .catch(e => {
        localState = e instanceof UnreadableReplyError ? 'unreadable' : 'error';
      });
  });

  function formatDate(iso: string): string {
    try {
      const d = new Date(iso);
      if (isNaN(d.getTime())) return '';
      const now = new Date();
      const diffMs = now.getTime() - d.getTime();
      const diffDays = Math.floor(diffMs / (1000 * 60 * 60 * 24));
      if (diffDays === 0) return 'today';
      if (diffDays === 1) return 'yesterday';
      if (diffDays < 7) return `${diffDays} days ago`;
      return d.toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: 'numeric' });
    } catch {
      return '';
    }
  }
</script>

<main class="home-view">
  <div class="home-content">
    {#if local}
      <h1 class="home-heading">Documents</h1>
      {#if localState === 'error'}
        <p class="empty-state">
          {#if $signedOutOf}Reconnect this browser to verso, then reload this page.{:else}Can't reach the verso server. Try again in a moment.{/if}
        </p>
      {:else if localState === 'unreadable'}
        <p class="empty-state">
          This page and the server may be from different versions. Reload the page. If that doesn't help, verso may need to be updated or restarted.
        </p>
      {:else if localState === 'ready'}
        <ul class="doc-list">
          {#each $workspaceDocs as d (d.local_id)}
            <li class="doc-item">
              <a href={docHref(d)} class="doc-link">
                <span class="doc-title">{d.title}</span>
                <span class="doc-meta">{docFilePath(d)}</span>
              </a>
            </li>
          {/each}
        </ul>
      {/if}
    {:else}
      <!-- On vso.pub the verso mark leads here, so this page tells a newcomer
           what verso is. Self-hosted servers keep the plain list. -->
      {#if IS_VSO_PUB && showHomeIntro(entries.length)}
        <p class="home-intro">
          A verso document is a Markdown file that carries its own revision history, comments,
          and suggested edits. Open one to read it, comment, or suggest a change.
          <a class="home-intro-link" href={landingUrl('home')}>Learn more about verso</a>
        </p>
      {/if}
      <h1 class="home-heading">Recent documents</h1>
      {#if entries.length === 0}
        <p class="empty-state">
          {#if IS_VSO_PUB}Documents you open on vso.pub will show up here.{:else}Share your first verso document to get started.{/if}
        </p>
      {:else}
        <ul class="doc-list">
          {#each entries as entry}
            <li class="doc-item">
              <a href={entry.url} class="doc-link">
                <span class="doc-title">{entry.title}</span>
                <span class="doc-meta">{formatDate(entry.visitedAt)}</span>
              </a>
            </li>
          {/each}
        </ul>
      {/if}
      {#if IS_VSO_PUB}
        <footer class="home-footer">
          <a href={landingUrl('home')}>About verso</a>
        </footer>
      {/if}
    {/if}
  </div>
</main>

<style>
  .home-view {
    flex: 1;
    overflow-y: auto;
    display: flex;
    justify-content: center;
    padding: 48px 24px;
  }

  .home-content {
    width: 100%;
    max-width: var(--content-max-width);
  }

  .home-heading {
    font-family: var(--font-body);
    font-size: var(--font-size-body);
    font-weight: 600;
    color: var(--ink);
    margin: 0 0 24px 0;
    letter-spacing: -0.01em;
  }

  .home-intro {
    font-family: var(--font-body);
    font-size: var(--font-size-body);
    line-height: 1.6;
    color: var(--ink-dim);
    margin: 0 0 40px 0;
  }

  .home-intro-link {
    white-space: nowrap;
  }

  .home-footer {
    margin-top: 64px;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
  }

  .home-footer a {
    color: var(--ink-faint);
    text-decoration: underline;
    text-decoration-color: var(--ink-ghost);
    text-underline-offset: 2px;
  }

  @media (hover: hover) {
    .home-footer a:hover {
      color: var(--ink-dim);
    }
  }

  .empty-state {
    font-family: var(--font-body);
    font-size: var(--font-size-body);
    color: var(--ink-dim);
    margin: 0;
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
    border-radius: 4px;
  }

  .doc-link {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 16px;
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

  .doc-title {
    font-family: var(--font-body);
    font-size: var(--font-size-body);
    color: var(--ink);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }

  .doc-meta {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
    white-space: nowrap;
    flex-shrink: 0;
  }
</style>
