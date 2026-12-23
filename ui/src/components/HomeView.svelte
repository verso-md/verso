<script lang="ts">
  import { loadRecentDocs, type RecentEntry } from '../lib/recentDocs';
  import { getWorkspaceDocs, UnreadableReplyError } from '../lib/api';
  import { getCapabilities, MAX_OPEN_ITEMS, type DaemonDocument, type OpenItem } from '../lib/daemonApi';
  import { asWorkspaceDoc, followDocuments, listOf, type DocList } from '../lib/liveDocuments';
  import { signedOutOf, workspaceDocs } from '../lib/stores';
  import { docHref, docFilePath } from '../lib/localNav';
  import { IS_VSO_PUB, landingUrl, showHomeIntro } from '../lib/vsoPub';
  import type { WorkspaceDoc } from '../lib/types';
  import LiveDocumentList from './LiveDocumentList.svelte';
  import OpenItemList from './OpenItemList.svelte';

  // Local: the daemon's documents, or the ones `verso serve` is serving.
  // Hosted: recently visited.
  let { local = false }: { local?: boolean } = $props();

  const RETRY_MS = 3000;

  let entries: RecentEntry[] = $state([]);
  let localState = $state<'loading' | 'ready' | 'error' | 'unreadable'>('loading');
  // The daemon's documents, kept up to date. Null on `verso serve`, which only
  // lists what it serves.
  let liveDocs = $state.raw<DaemonDocument[] | null>(null);
  let showSync = $state(false);
  let showControls = $state(false);
  // Null until fetched.
  let openItems = $state.raw<OpenItem[] | null>(null);
  let openItemsFailed = $state(false);

  // Which list is shown is in the URL, so that Back from a document leads to it.
  type View = DocList | 'review';
  const viewFromUrl = (): View => {
    const name = window.location.hash.slice(1);
    return name === 'review' || name === 'archived' || name === 'missing' ? name : 'documents';
  };
  let view = $state(viewFromUrl());
  $effect(() => {
    const update = () => { view = viewFromUrl(); };
    window.addEventListener('hashchange', update);
    return () => window.removeEventListener('hashchange', update);
  });

  const lists = $derived({
    documents: (liveDocs ?? []).filter(d => listOf(d) === 'documents'),
    archived: (liveDocs ?? []).filter(d => listOf(d) === 'archived'),
    missing: (liveDocs ?? []).filter(d => listOf(d) === 'missing'),
  });
  const views = $derived.by(() => {
    const items = openItems?.length;
    const all: { name: View; label: string; count: string }[] = [
      { name: 'documents', label: 'documents', count: `${lists.documents.length}` },
      { name: 'review', label: 'to review', count: items === undefined ? '' : items >= MAX_OPEN_ITEMS ? `${items}+` : `${items}` },
      { name: 'archived', label: 'archived', count: `${lists.archived.length}` },
      { name: 'missing', label: 'not found', count: `${lists.missing.length}` },
    ];
    // Without a document in them, the last two are only in the way.
    return all.filter(v => v.name === 'documents' || v.name === 'review' || v.name === view || v.count !== '0');
  });

  $effect(() => {
    if (!local) {
      entries = loadRecentDocs(window.location.origin);
      return;
    }
    return showLocalDocs();
  });

  /** Fill in the local list. Returns a function that stops updating it. */
  function showLocalDocs(): () => void {
    let stopped = false;
    let retry: ReturnType<typeof setTimeout> | undefined;
    let unfollow: (() => void) | undefined;

    async function start() {
      try {
        const capabilities = await getCapabilities();
        if (stopped) return;
        if (capabilities?.localDocuments) {
          showSync = capabilities.backgroundSync;
          showControls = capabilities.documentControls;
          unfollow = followDocuments(docs => {
            // Also with a single document: its controls, and what there is to
            // review in it, are here. (`/` goes to the document.)
            show(docs.filter(d => d.state !== 'MISSING').map(asWorkspaceDoc), false);
            liveDocs = docs;
          }, () => { localState = 'unreadable'; }, () => {
            // A list on view stays; the top bar says that it isn't live.
            if (liveDocs === null) localState = 'error';
          }, items => { openItems = items; }, () => { openItemsFailed = true; });
          return;
        }
        const docs = await getWorkspaceDocs();
        if (!stopped) show(docs, true);
      } catch (e) {
        if (stopped) return;
        localState = e instanceof UnreadableReplyError ? 'unreadable' : 'error';
        if (localState === 'error') retry = setTimeout(start, RETRY_MS);
      }
    }
    start();

    return () => {
      stopped = true;
      clearTimeout(retry);
      unfollow?.();
    };
  }

  /** Show `docs`, or, on arriving here (`mayLeave`), go to the only one. */
  function show(docs: WorkspaceDoc[], mayLeave: boolean): void {
    // One document has nothing to list: show it.
    if (mayLeave && docs.length <= 1) {
      window.location.replace(docs.length === 1 ? docHref(docs[0]) : '/');
      return;
    }
    workspaceDocs.set(docs);
    localState = 'ready';
  }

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
          {#if $signedOutOf}Reconnect this browser to verso to see your documents.{:else}Can't reach the verso server. Still trying.{/if}
        </p>
      {:else if localState === 'unreadable'}
        <p class="empty-state">
          This page and the server may be from different versions. Reload the page. If that doesn't help, verso may need to be updated or restarted.
        </p>
      {:else if localState === 'ready' && liveDocs}
        <nav class="views" aria-label="Lists">
          {#each views as v (v.name)}
            <a href="#{v.name}" aria-current={view === v.name ? 'page' : undefined}>{v.label} <span class="count">{v.count}</span></a>
          {/each}
        </nav>
        {#if view === 'review'}
          {#if openItems}
            <OpenItemList items={openItems} />
          {:else}
            <!-- Once there is a list, it stays when fetching it again fails. -->
            <p class="empty-state" role="status">
              {#if openItemsFailed}Can't load the comments and suggestions. Still trying.{:else}Loading…{/if}
            </p>
          {/if}
        {:else}
          <LiveDocumentList docs={lists[view]} list={view} hasOthers={liveDocs.length > 0} {showSync} {showControls} />
        {/if}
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

  .views {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 20px;
    margin: 0 0 16px;
    padding: 0 12px;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
  }

  .views a {
    padding: 4px 0;
    color: var(--ink-faint);
    text-decoration: none;
    border-bottom: 1px solid transparent;
  }

  .views a[aria-current] {
    color: var(--ink);
    border-bottom-color: var(--accent);
  }

  @media (hover: hover) {
    .views a:hover {
      color: var(--ink);
    }
  }

  .views a:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  @media (pointer: coarse) {
    .views a {
      padding: 12px 0;
    }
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
