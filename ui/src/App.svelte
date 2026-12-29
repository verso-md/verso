<script lang="ts">
  import TopBar from './components/TopBar.svelte';
  import DocumentView from './components/DocumentView.svelte';
  import SourceEditor from './components/SourceEditor.svelte';
  import DiffView from './components/DiffView.svelte';
  import HomeView from './components/HomeView.svelte';
  import RevisionSidebar from './components/RevisionSidebar.svelte';
  import ReviewPanel from './components/ReviewPanel.svelte';
  import OutlinePane from './components/OutlinePane.svelte';
  import ToastStack from './components/ToastStack.svelte';
  import SessionBanner from './components/SessionBanner.svelte';
  import SyncBanner from './components/SyncBanner.svelte';
  import RevisionStrip from './components/RevisionStrip.svelte';
  import { applyLatest, cancelRevisionRequest, clearRevisionSelection, exitCompare, latestDocument, showLinkedRevision, showsLinkedRevision } from './lib/revisionView';
  import { dropRevisionFromAddress, revisionQuery, revisionsInAddress } from './lib/revisionAddress';
  import { fetchLinkedRevision, RevisionLinkError } from './lib/revisionLink';
  import { stepHeading } from './lib/headingNav';
  import { doc, revisions, comments, suggestions, contributors, contributorsOrder, viewMode, sidebarOpen, reviewPanelOpen, outlinePaneOpen, currentDocId, setDocAuthor, workspaceDocs, outlineItems, activeHeadingId, loadError, syncStatus, pushToast, editMode, isDirty, editorBaseRev, selectedRevision, markDiskChanged, editorBaseContent, docEventGeneration } from './lib/stores';
  import { isNewerHead, diskChangeNotice } from './lib/committed';
  import { coalescedRefetch } from './lib/reviewRefetch';
  import { latestWins } from './lib/latestWins';
  import { settledNotice, type SettledMerge } from './lib/syncNotice';
  import { getDoc, getRevisions, getComments, getContributors, getSuggestions, getSyncStatus, getWorkspaceDocs, connectWS, docBase, HttpError, UnreadableReplyError } from './lib/api';
  import type { WsEvent, Doc, Revision } from './lib/types';

  import { get } from 'svelte/store';
  import { contributorLabel, isUnlisted } from './lib/contributor';
  import type { OutlineItem } from './lib/types';
  import { scrollIntoViewWithOffset } from './lib/scroll';
  import { connectTaskToggles } from './lib/taskSaving';
  import { connectGitAuthorNotice } from './lib/gitAuthorNotice';
  import { recordRecentDoc as recordRecentDocEntry } from './lib/recentDocs';
  import { IS_HOME_PAGE, IS_LOCAL_HOME } from './lib/localNav';

  // Locally, /home lists the documents being served (see localNav.ts).
  const isLocalHomeMode = IS_LOCAL_HOME;
  const isHomeMode = IS_HOME_PAGE;

  function recordRecentDoc(d: Doc) {
    // Keep the slug (if the current URL has one) so the recent-docs list
    // links to the nicer slugged URL rather than the bare /d/{doc_id} form.
    // Dedup across slugged/bare visits of the same doc_id happens downstream
    // in recordRecentDocEntry, so it's safe to store the URL as-visited here.
    const url = window.location.origin + window.location.pathname;
    const title = d.title || d.filename;
    const visitedAt = new Date().toISOString();
    recordRecentDocEntry(url, title, visitedAt);
  }

  let cleanup: (() => void) | null = null;

  // Reactive breakpoint flags — kept in sync via matchMedia listeners so that
  // resizing or rotating into a narrow viewport enforces drawer exclusivity even
  // when both drawers were opened at a wider width.
  // Every panel docks beside the column above 600px and overlays it below.
  // Up to 768px (tablets) there is room for only one docked panel next to a
  // readable column, so opening one closes the others.
  let singlePanel = $state(false); // ≤768px: one panel open at a time

  $effect(() => {
    document.title = $doc?.title ?? 'verso';
  });

  // Exit edit mode when switching to diff view or when navigating to a different document.
  $effect(() => {
    if ($viewMode !== 'doc') editMode.set(false);
  });

  $effect(() => {
    $currentDocId;
    editMode.set(false);
  });

  // A read-only document has no history, review, or edit controls (see
  // visibleControls), so nothing would close a panel left open from the
  // previous document.
  $effect(() => {
    if (!$doc?.read_only) return;
    sidebarOpen.set(false);
    reviewPanelOpen.set(false);
    editMode.set(false);
  });

  // Close the outline pane when entering edit mode — the outline toggle is hidden
  // in edit mode and there is no desktop backdrop, so it would be stuck open.
  $effect(() => {
    if ($editMode) outlinePaneOpen.set(false);
  });

  $effect(() => {
    if (!isHomeMode) return connectTaskToggles();
  });

  $effect(() => {
    if (!isHomeMode) return connectGitAuthorNotice();
  });

  // The author can change in git config, a config file or, by a CLI command, in the
  // document's own config, and only the last of these comes with a live update.
  $effect(() => {
    window.addEventListener('focus', refreshAuthor);
    return () => window.removeEventListener('focus', refreshAuthor);
  });

  // After a save, TopBar fetches the authoritative HEAD. Apply it exactly like
  // a `doc` event, so the editor reloads (or buffers, if the user kept typing)
  // even without a live WebSocket — unless what is shown or buffered is the
  // same revision or a newer one.
  $effect(() => {
    function onCommitted(e: Event) {
      const { content, head, revisions: revs, generation } =
        (e as CustomEvent<{ content: string; head: string; revisions: Revision[]; generation: number }>).detail;
      const current = pendingRemoteDoc?.head ?? get(doc)?.head ?? null;
      if (head === current) {
        // Same revision, different text: the save rewrote the working copy
        // without committing (Overwrite with HEAD's text). This was fetched
        // after the save, so it is what is on disk. Buffer it if the editor
        // is dirty again; it isn't an external change, so no notice.
        // HEAD can't order it against a `doc` event that arrived while it
        // was being fetched (an external edit doesn't move HEAD), so any
        // such event wins.
        if (generation !== get(docEventGeneration)) return;
        const known = pendingRemoteDoc ?? latestDocument();
        if (!known || known.content === content) return;
        if (get(editMode) && get(isDirty)) {
          pendingRemoteDoc = { content, head };
          return;
        }
      } else if (!isNewerHead(head, current, revs)) {
        return;
      }
      // TopBar only dispatches this for the document still open.
      handleWsEvent({ type: 'doc', content, head });
    }
    window.addEventListener('verso:committed', onCommitted);
    return () => window.removeEventListener('verso:committed', onCommitted);
  });

  // A save succeeded. Text buffered for the same revision is a disk change
  // the server already weighed against it (merged, or overwritten as the
  // user chose); draining it once the editor is clean would put that text
  // back. TopBar's reconcileHead then fetches what is on disk now.
  $effect(() => {
    function onSaved() {
      if (pendingRemoteDoc && pendingRemoteDoc.head === get(doc)?.head) pendingRemoteDoc = null;
    }
    window.addEventListener('verso:saved', onSaved);
    return () => window.removeEventListener('verso:saved', onSaved);
  });

  // "Reload" after a save conflicted with a change on disk: show what is on
  // disk now, discarding the editor's unsaved text (the user chose this).
  $effect(() => {
    function onReload(e: Event) {
      const detail = (e as CustomEvent<{ content: string; head: string | null; generation: number }>).detail;
      // A `doc` event that arrived while the file was being fetched is
      // newer (an external edit doesn't move HEAD, so HEAD can't tell): the
      // dirty editor buffered it, so load that instead.
      const newer = detail.generation !== get(docEventGeneration) ? pendingRemoteDoc ?? get(doc) : null;
      const { content, head } = newer ?? detail;
      // Counts as a document update: a save's reconcile fetched before this
      // reload is older and must not replace what the user just reloaded.
      docEventGeneration.update(n => n + 1);
      pendingRemoteDoc = null;
      markDiskChanged(false);
      applyLatest(content, head);
      // Outside edit mode no editor is mounted and editorBaseRev stays null.
      if (get(editMode)) {
        window.dispatchEvent(new CustomEvent('verso:remote-content', { detail: content }));
        editorBaseRev.set(head);
      }
    }
    window.addEventListener('verso:reload-doc', onReload);
    return () => window.removeEventListener('verso:reload-doc', onReload);
  });

  // Safety net: drains pendingRemoteDoc when isDirty transitions to false.
  // Covers two cases:
  //   1. "No changes" save path — the server skips the commit and emits no
  //      post-save WS echo, so pendingRemoteDoc would be stranded otherwise.
  //   2. Race where the post-save WS echo arrives before the HTTP response
  //      returns — the echo lands in the dirty branch (pendingRemoteDoc) and
  //      never gets applied by the normal clean-branch path.
  // In both cases we apply the full pending revision (content + head) and
  // notify the editor so CodeMirror stays in sync.
  $effect(() => {
    if (!$isDirty && pendingRemoteDoc !== null) {
      const pending = pendingRemoteDoc;
      pendingRemoteDoc = null;
      applyLatest(pending.content, pending.head);
      if (get(editMode)) {
        window.dispatchEvent(new CustomEvent('verso:remote-content', { detail: pending.content }));
        editorBaseRev.set(pending.head);
      }
    }
  });

  $effect(() => {
    const mq = window.matchMedia('(max-width: 768px)');
    singlePanel = mq.matches;
    function onChange(e: MediaQueryListEvent) { singlePanel = e.matches; }
    mq.addEventListener('change', onChange);
    return () => mq.removeEventListener('change', onChange);
  });

  let contentArea: HTMLElement | null = $state(null);

  /**
   * The skip link: past the top bar to the document. Into the editor when
   * editing; otherwise onto the content area, so the next Tab reaches the
   * document's first highlight or link. A button, not an href="#...", so the
   * URL's fragment (a heading or comment link) is left alone.
   */
  function skipToDocument() {
    // Below 600px the panels are drawers over the document: close them, or
    // focus would land on text they hide.
    if (window.matchMedia('(max-width: 600px)').matches) {
      outlinePaneOpen.set(false);
      sidebarOpen.set(false);
      reviewPanelOpen.set(false);
    }
    const editor = contentArea?.querySelector<HTMLElement>('.cm-content');
    if (editor) {
      editor.focus({ preventScroll: true });
      return;
    }
    const area = contentArea;
    if (!area) return;
    // Focusable only for this: a lasting tabindex would have clicks on the
    // text focus <main> instead of <body>, which focus recovery reads as
    // "focus was lost".
    area.tabIndex = -1;
    area.addEventListener('blur', () => area.removeAttribute('tabindex'), { once: true });
    area.focus({ preventScroll: true });
  }

  function isInputFocused(): boolean {
    const el = document.activeElement;
    if (!el) return false;
    const tag = el.tagName.toLowerCase();
    // A ticked checkbox keeps focus but takes no text.
    if (el instanceof HTMLInputElement && el.type === 'checkbox') return false;
    return tag === 'input' || tag === 'textarea' || (el as HTMLElement).isContentEditable;
  }

  // The heading [ / ] last moved to. Steps start from it rather than from
  // activeHeadingId, which lags the smooth scroll and stops changing near the
  // end of the document. Cleared when the reader scrolls or navigates by
  // other means, so stepping then starts from what they are looking at.
  let lastNavHeadingId: string | null = null;
  // Keys that neither scroll nor move focus, so they keep the anchor.
  const KEEPS_NAV_HEADING = new Set(['[', ']', 'Shift', 'Control', 'Meta', 'Alt', 'CapsLock']);
  function forgetNavHeading() {
    lastNavHeadingId = null;
  }

  // A different document, revision or live reload has its own headings; slugs
  // like "introduction" can repeat across them.
  $effect(() => {
    void $outlineItems;
    forgetNavHeading();
  });

  function handleKeydown(e: KeyboardEvent) {
    if (!KEEPS_NAV_HEADING.has(e.key)) forgetNavHeading();
    if (isHomeMode) return;
    if ((e.metaKey || e.ctrlKey) && e.key === 's' && get(editMode)) {
      e.preventDefault();
      // A held key would open the save prompt and then confirm it.
      if (e.repeat) return;
      window.dispatchEvent(new CustomEvent('verso:save-request'));
      return;
    }
    if (get(editMode)) return;
    // While comparing, there is no outline and DiffView uses [ and ] for changes.
    if (get(viewMode) !== 'doc') return;
    if (!get(outlinePaneOpen)) return;
    if (isInputFocused()) return;
    if (e.key !== ']' && e.key !== '[') return;

    const items = get(outlineItems);
    const headings = items.filter((i): i is Extract<OutlineItem, { type: 'heading' }> => i.type === 'heading');
    if (!headings.length) return;

    const targetId = stepHeading(headings.map(h => h.id), lastNavHeadingId, get(activeHeadingId), e.key === ']' ? 1 : -1);

    if (targetId) {
      e.preventDefault();
      lastNavHeadingId = targetId;
      const el = document.getElementById(targetId);
      if (el) scrollIntoViewWithOffset(el);
      history.replaceState(null, '', '#' + encodeURIComponent(targetId));
    }
  }

  // On phones and tablets, only one panel open at a time. Each effect
  // subscribes to exactly one panel store, so opening a panel closes the
  // others without the "one store always wins" problem a shared condition
  // has. singlePanel (matchMedia-driven) rather than a window.innerWidth
  // snapshot re-enforces this when the viewport is resized or rotated into
  // the narrow range with several panels open (then outline, history,
  // review is the order that wins).
  $effect(() => {
    if ($outlinePaneOpen && singlePanel) {
      sidebarOpen.set(false);
      reviewPanelOpen.set(false);
    }
  });

  $effect(() => {
    if ($sidebarOpen && singlePanel) {
      outlinePaneOpen.set(false);
      reviewPanelOpen.set(false);
    }
  });

  $effect(() => {
    if ($reviewPanelOpen && singlePanel) {
      outlinePaneOpen.set(false);
      sidebarOpen.set(false);
    }
  });

  /** Local ID of the document in the current URL (`/d/<id>`), or null for the default one. */
  function parseDocIdFromUrl(): string | null {
    const match = window.location.pathname.match(/^\/d\/(.+?)(?:\/)?$/);
    return match ? decodeURIComponent(match[1]) : null;
  }

  // Which document's suggestions the `suggestions` store holds.
  let suggestionsDocId: string | null | undefined;
  // Every loader that replaces the whole comments or suggestions list takes a
  // ticket before fetching, so an older response (a document load that began
  // before a `review` refetch, say) can't overwrite a newer one.
  const commentsOrder = latestWins();
  const suggestionsOrder = latestWins();

  /** Loading the revision that the address names, with nothing to show meanwhile. */
  let openingRevision = $state(false);

  /**
   * Load a document by local ID (null = default document), at the revision that the
   * address names, if any. Returns true on success.
   */
  async function loadDocument(docId: string | null): Promise<boolean> {
    loadError.set(null);
    cancelRevisionRequest();
    const asked = revisionsInAddress();
    openingRevision = false;
    if (asked.length > 0) {
      if (!showsLinkedRevision(docId, asked)) {
        // Whatever is on screen isn't the revision asked for: take it away at once.
        exitCompare();
        editMode.set(false);
        openingRevision = true;
        doc.set(null);
        clearRevisionSelection();
        revisions.set([]);
        comments.set([]);
        suggestions.set([]);
        // The outline stays open beside the loading text, or an error.
        outlineItems.set([]);
        activeHeadingId.set(null);
      } else if (suggestionsDocId === docId) {
        // It's on screen, and doesn't change (a click on a heading's link, say).
        // Drop a load for wherever the reader has come back from.
        docLoadGeneration++;
        return true;
      }
    }
    // A navigation always supersedes any in-flight reconnect refetch for the
    // previously-viewed document — bump the generation so that fetch discards
    // its result instead of clobbering the newly-loaded document's state.
    reviewDataGeneration++;
    const generation = ++docLoadGeneration;
    const eventGeneration = get(docEventGeneration);
    // Clear the previous document's suggestions right away, so none of them
    // can be acted on against this one while its own are loading (or if they
    // fail to load). A failed load leaves the list empty.
    if (suggestionsDocId !== docId) suggestions.set([]);
    suggestionsDocId = docId;
    const suggestionsTicket = suggestionsOrder.begin();
    const commentsTicket = commentsOrder.begin();
    const contributorsTicket = contributorsOrder.begin();
    getSuggestions(docId)
      .then(s => {
        if (get(currentDocId) === docId) suggestionsOrder.apply(suggestionsTicket, () => suggestions.set(s));
      })
      .catch(e => console.error('Failed to load suggestions:', e));
    try {
      // Fetch the document first so a 404 always throws HttpError before any
      // sibling fetch (which throws plain Error) can win the race.
      const d = await getDoc(docId);
      // Contributors load alongside revisions so history never renders
      // before names are known. A failure here is not fatal.
      const list = getRevisions(docId);
      const [c, r, ct, linked] = await Promise.all([
        getComments(docId),
        list,
        getContributors(docId).catch(() => null),
        asked.length > 0 ? fetchLinkedRevision(asked, docId, list) : null,
      ]);
      // The reader moved on while this was loading, perhaps to another document
      // and back: the later load has the newer content.
      if (generation !== docLoadGeneration) return false;
      openingRevision = false;
      if (linked) {
        showLinkedRevision(d, linked, docId, asked[0]);
      } else {
        clearRevisionSelection();
        doc.set(d);
      }
      commentsOrder.apply(commentsTicket, () => comments.set(c));
      revisions.set(r);
      // Contributors are per document: never show the previous one's.
      contributorsOrder.apply(contributorsTicket, () => contributors.set(ct ?? []));
      // Without the list, an agent's comments read as the person's own: try again.
      if (!ct) refetchContributors();
      // A live update that landed meanwhile may be newer than what was just shown.
      if (eventGeneration !== get(docEventGeneration)) refetchDocData();
      return true;
    } catch (e) {
      if (generation !== docLoadGeneration) return false;
      openingRevision = false;
      if (e instanceof RevisionLinkError) {
        loadError.set(e);
        return false;
      }
      // fetch() throws TypeError for network errors (server unreachable).
      // Doc-fetch endpoints throw HttpError; sibling fetches throw plain Error.
      console.error('Failed to load document:', e);
      if (e instanceof TypeError) {
        loadError.set('network');
      } else if (e instanceof HttpError && e.status === 404) {
        loadError.set('not-found');
      } else if (e instanceof HttpError && e.status === 401) {
        loadError.set('signed-out');
      } else if (e instanceof UnreadableReplyError) {
        loadError.set('unreadable');
      } else {
        // Unexpected HTTP errors (5xx, etc.) — show the network error state as a fallback.
        loadError.set('network');
      }
      return false;
    }
  }

  /** Load a document the reader moved to, then follow its changes. */
  async function openDocument(docId: string | null): Promise<boolean> {
    const ok = await loadDocument(docId);
    if (ok && get(currentDocId) === docId) {
      if (connectedDocId !== docId) connectAndListen();
      // Back where the socket already is (or a `#heading` change): polling may
      // have stopped for a document visited in between.
      else startSyncPolling();
    }
    return ok;
  }

  /** Give up on a link whose revision can't be shown. */
  function openLatestInstead() {
    dropRevisionFromAddress('push');
    void openDocument(get(currentDocId));
  }

  /** Navigate to a cross-document link. `suffix` is its `?rev=…` and `#…`, if any. */
  function navigateToDoc(docId: string, suffix: string) {
    exitCompare();
    currentDocId.set(docId);
    window.history.pushState({ docId }, '', `${docBase(docId)}${suffix}`);
    openDocument(docId).then(ok => {
      if (ok && window.location.hash) {
        // Explicitly dispatch hashchange since pushState already set the hash,
        // so setting window.location.hash to the same value won't fire the event.
        window.dispatchEvent(new HashChangeEvent('hashchange'));
      }
    });
  }

  /** Handle browser back/forward navigation. */
  function handlePopState(_e: PopStateEvent) {
    // Parse the document ID from the URL rather than relying on e.state,
    // which may be null on initial load, reload, or direct navigation.
    // In remote server mode (__VERSO_API__ is set), the URL path is the API
    // base, not a local document's — skip local routing.
    const docId = window.__VERSO_API__ ? null : parseDocIdFromUrl();
    if (docId !== get(currentDocId)) exitCompare();
    currentDocId.set(docId);
    openDocument(docId);
  }

  function handleNavigateEvent(e: CustomEvent<{ docId: string; suffix: string }>) {
    navigateToDoc(e.detail.docId, e.detail.suffix);
  }

  let docRefreshInFlight = false;
  let docRefreshPending = false;
  let syncMergedInFlight = false;
  // Holds the most recent remote 'doc' event received while the editor is dirty.
  // Single-slot: if multiple remote revisions arrive while dirty, only the latest
  // is kept (intermediates are silently dropped). This is fine because the server
  // already holds the full history; the post-save WS echo carries the merged result.
  let pendingRemoteDoc: { content: string; head: string | null } | null = null;
  async function refetchOnSyncMerged(event: SettledMerge) {
    const docId = get(currentDocId);

    // Coalesce overlapping sync:merged events (e.g. buffered WS replays on
    // reconnect) so we don't fire duplicate toasts or race on store writes.
    // What this merge settled is still worth saying: no other toast will.
    const settled = settledNotice(event);
    if (syncMergedInFlight) {
      if (settled) pushToast(settled, 8000);
      return;
    }
    syncMergedInFlight = true;
    try {
      // Snapshot existing revisions to detect which remote revision(s) were merged,
      // so we can pick a contributor other than the auto-merge author.
      const before = new Set(get(revisions).map(r => r.rev_id));
      const commentsTicket = commentsOrder.begin();
      const suggestionsTicket = suggestionsOrder.begin();
      const contributorsTicket = contributorsOrder.begin();
      const [d, c, r, s, ct] = await Promise.all([
        getDoc(docId),
        getComments(docId),
        getRevisions(docId),
        getSuggestions(docId).catch(() => null),
        getContributors(docId).catch(() => null),
      ]);
      // The reader opened another document while this was in flight.
      if (get(currentDocId) !== docId) return;
      // Refetch contributors so the toast below can name a new author.
      // One revision on screen stays there, as for any other update.
      if (get(selectedRevision) !== null) {
        applyLatest(d.content, d.head);
      } else if (get(doc)) {
        clearRevisionSelection();
        doc.set(d);
      }
      // Counts as a document update: an older fetch still in flight (a save's
      // reconcile, a reconnect catch-up) must not replace it.
      docEventGeneration.update(n => n + 1);
      commentsOrder.apply(commentsTicket, () => comments.set(c));
      revisions.set(r);
      if (ct) contributorsOrder.apply(contributorsTicket, () => contributors.set(ct));
      if (s) suggestionsOrder.apply(suggestionsTicket, () => suggestions.set(s));

      // Find the newly-arrived revision whose author is a real contributor.
      // Skip the local auto-merge commit — the server stores its contributor
      // as the exact string "verso-merge" (see serve.rs / cli.rs). Equality
      // instead of startsWith so a future `verso-merge-bot` (if it ever
      // exists) still surfaces through the toast.
      const incoming = r.find(rev => !before.has(rev.rev_id) && rev.contributor !== 'verso-merge');
      const author = incoming ? contributorLabel(incoming.contributor, get(contributors)) : null;
      const merged = `Merged revision from ${author?.label ?? 'remote'}`;
      if (settled) pushToast(`${merged}. ${settled}`, 8000, undefined, author?.agent);
      else pushToast(merged, undefined, undefined, author?.agent);
    } catch (e) {
      console.error('Failed to refresh after sync:merged:', e);
      if (settled) pushToast(settled, 8000);
    } finally {
      syncMergedInFlight = false;
    }
  }

  /** Apply a newer revision of the open document (from a `doc` message or a
   *  reconnect catch-up) without clobbering unsaved edits or an old revision
   *  the reader chose to view. */
  function applyRemoteDoc(event: { content: string; head: string | null }) {
    docEventGeneration.update(n => n + 1);
    if (get(editMode) && get(isDirty)) {
      // Editor has unsaved changes — buffer this revision rather than
      // clobbering the working copy. After the user saves, the post-save
      // WS echo arrives as a new 'doc' event with isDirty=false and carries
      // the server-merged result; that event applies normally and sets
      // pendingRemoteDoc = null. The $effect safety net below handles the
      // "no changes" save path where no post-save echo is sent.
      //
      // Same HEAD, different text: the file was edited outside the editor
      // (a commit, including our own save, moves HEAD). Say so now; the
      // save merges it in or asks (see TopBar's doSave).
      const notice = diskChangeNotice(event, pendingRemoteDoc ?? get(doc), get(editorBaseContent));
      if (notice !== null) markDiskChanged(notice);
      pendingRemoteDoc = { content: event.content, head: event.head };
    } else {
      // Editor is clean (or not in edit mode): apply the incoming revision,
      // behind the one the reader chose to view, if any. Don't cancel a
      // pending history click: the reader still gets what they asked for.
      applyLatest(event.content, event.head);
      pendingRemoteDoc = null;
      // Notify the source editor (if mounted) so it can update its CodeMirror
      // content to match the new server head without marking the buffer dirty.
      if (get(editMode)) {
        window.dispatchEvent(new CustomEvent('verso:remote-content', { detail: event.content }));
        editorBaseRev.set(event.head);
      }
    }
  }

  let docRefresh: Promise<void> = Promise.resolve();
  /** Refresh the revision list and contributors after the document changed.
   *  Resolves once the list is current (or rejects if a fetch failed). */
  function refreshRevisions(): Promise<void> {
    // Trailing-refresh coalescing: if a 'doc' event arrives while a fetch
    // is in flight, mark it pending rather than dropping it. The in-flight
    // fetch may have started before the second push landed on the server,
    // so its result could be stale; the pending flag ensures one more fetch
    // runs after the current one completes to pick up any missed revisions.
    if (docRefreshInFlight) {
      docRefreshPending = true;
      return docRefresh;
    }
    docRefreshInFlight = true;
    docRefresh = (async () => {
      try {
        do {
          docRefreshPending = false;
          const docId = get(currentDocId);
          const contributorsTicket = contributorsOrder.begin();
          const [r, ct] = await Promise.all([
            getRevisions(docId),
            getContributors(docId),
          ]);
          if (get(currentDocId) !== docId) continue;
          revisions.set(r);
          contributorsOrder.apply(contributorsTicket, () => contributors.set(ct));
        } while (docRefreshPending);
      } finally {
        docRefreshInFlight = false;
        docRefreshPending = false;
      }
    })();
    return docRefresh;
  }

  function handleWsEvent(event: WsEvent) {
    switch (event.type) {
      case 'doc': {
        applyRemoteDoc(event);
        refreshRevisions().catch(e => console.error('Failed to refresh sidebar data after remote push:', e));
        break;
      }
      case 'comment':
        // A newer live update supersedes any in-flight reconnect refetch —
        // bump the generation so that fetch discards its (now stale) result.
        reviewDataGeneration++;
        comments.update(c => {
          const idx = c.findIndex(x => x.id === event.comment.id);
          if (idx >= 0) {
            const updated = [...c];
            updated[idx] = event.comment;
            return updated;
          }
          return [...c, event.comment];
        });
        if (isUnlisted(event.comment.contributor, get(contributors))) refetchContributors();
        break;
      case 'suggestion':
        reviewDataGeneration++;
        suggestions.update(s => {
          const idx = s.findIndex(x => x.id === event.suggestion.id);
          if (idx >= 0) {
            const updated = [...s];
            updated[idx] = event.suggestion;
            return updated;
          }
          return [...s, event.suggestion];
        });
        if (isUnlisted(event.suggestion.contributor, get(contributors))) refetchContributors();
        break;
      case 'review':
        refetchReviewData();
        refetchContributors();
        break;
      case 'sync:merged':
        refetchOnSyncMerged(event);
        break;
    }
  }

  let syncPollTimer: ReturnType<typeof setInterval> | null = null;

  async function pollSyncStatus() {
    const docId = get(currentDocId);
    try {
      const s = await getSyncStatus(docId);
      if (get(currentDocId) !== docId) return;
      syncStatus.set(s);
      // A hosted server never syncs a document, so there is nothing more to
      // learn. Locally, that can change at any time: the daemon starts and
      // stops syncing a document, for example when it is shared or deleted.
      // Leave the `enabled: false` snapshot in place so the TopBar indicator
      // stays hidden correctly.
      if (!s.enabled && window.__VERSO_API__ && syncPollTimer !== null) {
        clearInterval(syncPollTimer);
        syncPollTimer = null;
      }
    } catch {
      if (get(currentDocId) !== docId) return;
      // On fetch failure, clear the store so the TopBar indicator and
      // banner can't keep showing a stale "synced/conflict/error" value
      // while /api/sync-status is unreachable. The poller retries on the
      // next tick; if this was transient the next poll restores the state.
      syncStatus.set(null);
    }
  }

  function startSyncPolling() {
    if (syncPollTimer !== null) return;
    syncPollTimer = setInterval(pollSyncStatus, 10000);
    // Kick off the initial poll *after* assigning the timer so that if a hosted
    // server reports `enabled: false`, pollSyncStatus() can clear the
    // interval it just saw rather than racing against a null timer.
    pollSyncStatus();
  }

  function stopSyncPolling() {
    if (syncPollTimer !== null) {
      clearInterval(syncPollTimer);
      syncPollTimer = null;
    }
    // Clear the store so a remount (e.g. home → doc navigation) doesn't
    // briefly show stale sync state before the first poll lands.
    syncStatus.set(null);
  }

  // Bumped on every navigation and every live comment/suggestion WS event, so
  // an in-flight refetch can detect it's been superseded and drop its (now
  // stale) result instead of clobbering newer state.
  let reviewDataGeneration = 0;
  // A WS reconnect (Fly machine restart, backoff window, etc.) can miss broadcasts
  // sent while disconnected — the broadcast channel is per-process and best-effort
  //. Refetch comments/suggestions on reconnect so the gap self-heals
  // instead of requiring a manual reload.
  // Also run on a `review` message, which the server sends when comments or
  // suggestions changed without a per-item message (a CLI comment, a push).
  const refetchReviewData = coalescedRefetch(async () => {
    const docId = get(currentDocId);
    const generation = reviewDataGeneration;
    const commentsTicket = commentsOrder.begin();
    const suggestionsTicket = suggestionsOrder.begin();
    // A failure of either list rejects, so coalescedRefetch retries both.
    const [c, s] = await Promise.all([
      getComments(docId),
      getSuggestions(docId),
    ]);
    if (get(currentDocId) !== docId || generation !== reviewDataGeneration) return false;
    // A loader that began after this one and already wrote has newer lists.
    commentsOrder.apply(commentsTicket, () => comments.set(c));
    suggestionsOrder.apply(suggestionsTicket, () => suggestions.set(s));
    return true;
  });

  // A comment or suggestion that arrives live carries its author's name, but not
  // the agent that acted for them: only the contributor list has that.
  const refetchContributors = coalescedRefetch(async () => {
    const docId = get(currentDocId);
    const ticket = contributorsOrder.begin();
    const ct = await getContributors(docId);
    if (get(currentDocId) !== docId) return false;
    contributorsOrder.apply(ticket, () => contributors.set(ct));
    return true;
  }, { onError: e => console.error('Failed to refetch contributors:', e) });

  // Bumped by every document load, so an earlier load or reconnect catch-up
  // (even of the same document) drops its result.
  let docLoadGeneration = 0;
  // The same gap can hide a revision pushed meanwhile: refetch the document
  // and, through refreshRevisions, its history. The document goes through
  // applyRemoteDoc like a `doc` message, so a dirty editor keeps its text
  // (the revision is buffered) and an old revision on view stays put.
  const refetchDocData = coalescedRefetch(async () => {
    const docId = get(currentDocId);
    const loadGeneration = docLoadGeneration;
    const eventGeneration = get(docEventGeneration);
    const d = await getDoc(docId);
    if (get(currentDocId) !== docId || loadGeneration !== docLoadGeneration) return false;
    // A `doc` message (or a save, or a reload) that landed meanwhile may be
    // newer than this fetch.
    if (eventGeneration !== get(docEventGeneration)) return false;
    const known = pendingRemoteDoc ?? latestDocument();
    if (known && (known.content !== d.content || known.head !== d.head)) {
      applyRemoteDoc({ content: d.content, head: d.head });
    }
    // A failure rejects, so coalescedRefetch tries again.
    await refreshRevisions();
    return true;
  }, { onError: e => console.error('Failed to refetch the document after reconnecting:', e) });

  // Only so that the page shows who the next write is by: the server refuses one by
  // another author than the page shows.
  const refetchAuthor = coalescedRefetch(async () => {
    const docId = get(currentDocId);
    const { author } = await getDoc(docId);
    if (get(currentDocId) !== docId) return false;
    setDocAuthor(docId, author ?? null);
    return true;
  }, { maxErrorRetries: 0, onError: e => console.error('Failed to refetch the author:', e) });

  function refreshAuthor() {
    // A hosted server has none, and neither has the home page.
    if (!window.__VERSO_API__ && get(doc)) void refetchAuthor();
  }

  /** Catch up on everything a connection gap may have hidden. */
  function refetchAfterReconnect() {
    refetchReviewData();
    refetchContributors();
    refetchDocData();
  }

  // Whether the document list has been asked for and answered (or failed).
  // Until then, which kind of server this is (workspace or not) is unknown.
  let workspaceDocsKnown = $state(false);

  function refreshWorkspaceDocs(): Promise<void> {
    return getWorkspaceDocs()
      .then(docs => workspaceDocs.set(docs))
      .catch(() => {}) // Hosted servers have no /api/workspace
      .finally(() => { workspaceDocsKnown = true; });
  }

  // The document the WebSocket is for; undefined before the first connect.
  let connectedDocId: string | null | undefined;

  /**
   * Connect the WebSocket after a successful load. Safe to call more than once.
   */
  function connectAndListen() {
    // Also fetched on mount; again here so a Retry after a failed startup
    // recovers the document list along with the document.
    refreshWorkspaceDocs();

    const docId = get(currentDocId);
    // Each document has its own socket. After a move to another document, this
    // one stays up until that one has loaded: ignore what it still delivers.
    const isOpen = () => get(currentDocId) === docId;
    cleanup?.();
    connectedDocId = docId;
    cleanup = connectWS(
      event => {
        if (!isOpen()) return;
        // `verso serve` sends this once it has subscribed the socket: refetch for
        // changes made between loading the document (or losing the last socket)
        // and that. A hosted server doesn't send it, hence the callback below.
        if (event.type === 'connected') refetchAfterReconnect();
        if (event.type === 'connected' || event.type === 'doc' || event.type === 'review') refreshAuthor();
        handleWsEvent(event);
      },
      () => { if (isOpen()) refetchAfterReconnect(); },
      docId,
    );

    // Sync state is per document too.
    stopSyncPolling();
    startSyncPolling();
  }

  // This $effect reads no reactive signals so it runs exactly once on mount
  // (equivalent to onMount). Do not add reactive reads here — that would cause
  // loadDocument and connectWS to re-fire on every reactive change.
  $effect(() => {
    // Home mode has no document to load.
    if (isHomeMode) return;

    let cancelled = false;

    // The document list (and the Home button that leads to it) doesn't
    // depend on this document loading.
    refreshWorkspaceDocs();

    // Before anything has loaded: Back must work from a link that can't be shown.
    window.addEventListener('popstate', handlePopState);
    window.addEventListener('verso:navigate', handleNavigateEvent as EventListener);

    // Await loadDocument before opening the WS so that doc is non-null when
    // the first WS 'doc' event arrives — the update handler silently drops
    // events when doc is null.
    (async () => {
      // In remote server mode (__VERSO_API__ is set), the URL path is the API
      // base, not a local document's — skip local routing.
      const docId = window.__VERSO_API__ ? null : parseDocIdFromUrl();
      if (docId) {
        currentDocId.set(docId);
      }
      const ok = await loadDocument(docId ?? null);

      if (cancelled) return;

      // Only connect WS and register listeners when the initial load succeeds.
      // On network error, connectAndListen() is called by the Retry button after
      // a successful retry.
      if (ok) {
        // Record this document in recent history when served from a remote
        // server (i.e. __VERSO_API__ is set, meaning we're on vso.pub or
        // similar). Skip in local workspace mode.
        if (window.__VERSO_API__) {
          const currentDoc = get(doc);
          if (currentDoc) recordRecentDoc(currentDoc);
        }
        connectAndListen();
      }
    })();

    return () => {
      cancelled = true;
      cleanup?.();
      stopSyncPolling();
      window.removeEventListener('popstate', handlePopState);
      window.removeEventListener('verso:navigate', handleNavigateEvent as EventListener);
    };
  });
</script>

<svelte:window onkeydown={handleKeydown} onwheel={forgetNavHeading} ontouchmove={forgetNavHeading} onpointerdown={forgetNavHeading} />

<div class="app-layout">
  <!-- Only with a document to skip to: not on the home page or an error page. -->
  {#if !isHomeMode && $doc && !$loadError}
    <button type="button" class="skip-link" onclick={skipToDocument}>Skip to document</button>
  {/if}
  <TopBar />
  <SessionBanner />
  {#if !isHomeMode}
    <SyncBanner />
  {/if}
  <div class="app-body">
    {#if isHomeMode}
      <HomeView local={isLocalHomeMode} />
    {:else}
      {#if $outlinePaneOpen && $viewMode === 'doc'}
        <OutlinePane />
        <button
          class="outline-backdrop"
          data-panel-backdrop="outline"
          type="button"
          aria-label="Close outline"
          onclick={() => outlinePaneOpen.set(false)}
        ></button>
      {/if}
      <main
        bind:this={contentArea}
        class="content-area"
        class:outline-open={$outlinePaneOpen && $viewMode === 'doc'}
        class:sidebar-open={$sidebarOpen}
        class:review-open={$reviewPanelOpen}
        class:edit-mode={$editMode && $viewMode === 'doc'}
      >
        {#if $loadError === 'network'}
          <div class="error-state">
            <p class="error-title">Can't reach the server.</p>
            <p class="error-body">The verso server isn't responding right now. Try again in a moment.</p>
            <button type="button" class="retry-button" onclick={async () => { if (await loadDocument($currentDocId)) connectAndListen(); }}>Retry</button>
          </div>
        {:else if $loadError === 'signed-out'}
          <!-- SessionBanner says how to reconnect. -->
          <div class="error-state">
            <p class="error-title">This document couldn't be loaded.</p>
            <p class="error-body">Reconnect this browser to verso, then try again.</p>
            <button type="button" class="retry-button" onclick={async () => { if (await loadDocument($currentDocId)) connectAndListen(); }}>Retry</button>
          </div>
        {:else if $loadError === 'unreadable'}
          <div class="error-state">
            <p class="error-title">This page and the server may be from different versions.</p>
            <p class="error-body">The server sent a reply this page can't read. Reload the page. If that doesn't help, verso may need to be updated or restarted.</p>
            <button type="button" class="retry-button" onclick={() => window.location.reload()}>Reload</button>
          </div>
        {:else if $loadError === 'not-found'}
          <div class="error-state">
            <p class="error-title">This document couldn't be found.</p>
            {#if window.__VERSO_API__}
              <p class="error-body">The link may be broken, or the document may not have been published. Ask the person who shared it to send you a new link.</p>
              <p class="error-doc-id">{window.location.pathname}</p>
            {:else if !workspaceDocsKnown}
              <!-- Which copy fits depends on the document list; wait for it. -->
            {:else if $workspaceDocs.length > 1}
              <p class="error-body">None of the documents served here is at this path. It may have been moved, renamed, or deleted.</p>
              <p class="error-doc-id">{window.location.pathname}</p>
              <a class="retry-button" href="/home">All documents</a>
            {:else}
              <p class="error-body">This server isn't serving a document at this path.</p>
              <p class="error-doc-id">{window.location.pathname}</p>
              <a class="retry-button" href="/">Open the document</a>
            {/if}
          </div>
        {:else if $loadError instanceof RevisionLinkError}
          <div class="error-state">
            <p class="error-title">This revision can't be shown.</p>
            <p class="error-body">
              {#if $loadError.problem === 'invalid'}
                The link doesn't name a valid revision. It needs a revision ID, or at least the first 8 characters of one.
              {:else if $loadError.problem === 'several'}
                The link names more than one revision.
              {:else if $loadError.problem === 'ambiguous'}
                More than one revision has an ID that starts like this. Ask for a link with the full ID.
              {:else if $loadError.problem === 'unknown'}
                The document has no such revision here. The link may be broken, or the revision may not have been pushed.
              {:else if $loadError.problem === 'refused'}
                The server doesn't let you see it.
              {:else}
                The server couldn't provide it.
              {/if}
              {$loadError.reason ?? ''}
            </p>
            <p class="error-doc-id">{revisionQuery(window.location.search).slice(0, 80)}</p>
            {#if $loadError.problem === 'failed'}
              <button type="button" class="retry-button" onclick={() => openDocument($currentDocId)}>Retry</button>
            {/if}
            <button type="button" class="retry-button" onclick={openLatestInstead}>Open the latest revision</button>
          </div>
        {:else if openingRevision}
          <div class="error-state" role="status">
            <p class="error-body">Loading revision…</p>
          </div>
        {:else if $viewMode === 'doc' && $editMode}
          <SourceEditor />
        {:else if $viewMode === 'doc'}
          <RevisionStrip />
          <DocumentView />
        {:else}
          <DiffView />
        {/if}
      </main>
      {#if $sidebarOpen}
        <button
          class="sidebar-backdrop"
          data-panel-backdrop="history"
          type="button"
          aria-label="Close sidebar"
          onclick={() => sidebarOpen.set(false)}
        ></button>
        <RevisionSidebar />
      {/if}
      {#if $reviewPanelOpen}
        <button
          class="review-panel-backdrop"
          data-panel-backdrop="review"
          type="button"
          aria-label="Close review panel"
          onclick={() => reviewPanelOpen.set(false)}
        ></button>
        <ReviewPanel />
      {/if}
    {/if}
  </div>
  <ToastStack />
</div>

<style>
  .app-layout {
    display: flex;
    flex-direction: column;
    height: 100%;
  }

  .app-body {
    display: flex;
    flex: 1;
    overflow: hidden;
  }

  .content-area {
    flex: 1;
    overflow-y: auto;
    overflow-x: hidden;
    position: relative;
    scroll-padding-top: 16px; /* guards native browser anchor navigation; JS-driven scroll uses scrollIntoViewWithOffset() */
  }

  /* --panel-left / --panel-right: width of the docked panels on each side
   * of .content-area. Panels that become fixed overlays on narrow viewports
   * don't take space, so they contribute nothing there.
   *
   * --column-margin-left: margin-left for the reading/editing column
   * (DocumentView, SourceEditor, DiffView's prose view). It keeps the column where it would sit
   * with no panels open (centered in the full width: 100% + both panels),
   * and shifts it only as far as needed to stay clear of a panel. The
   * panel vars resolve here; 100% is substituted where the property is
   * used, so it refers to the column's parent, whose width already
   * excludes the panels. With no panels open this equals margin: 0 auto. */
  .content-area {
    --panel-left: 0px;
    --panel-right: 0px;
    --column-margin-left: clamp(
      0px,
      (100% + var(--panel-right) - var(--panel-left) - var(--content-max-width)) / 2,
      100% - var(--content-max-width)
    );
  }

  @media (min-width: 601px) {
    .content-area.outline-open {
      --panel-left: var(--outline-width);
    }

    .content-area.sidebar-open,
    .content-area.review-open {
      --panel-right: var(--sidebar-width);
    }

    .content-area.sidebar-open.review-open {
      --panel-right: calc(2 * var(--sidebar-width));
    }
  }

  /* Focused only by the skip link; its outline would frame the whole page. */
  .content-area:focus {
    outline: none;
  }

  /* Off-screen until focused: the first Tab on a page load reveals it. */
  .skip-link {
    position: fixed;
    top: 6px;
    left: 8px;
    z-index: 300;
    padding: 6px 12px;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink);
    background: var(--bg-raised);
    border: var(--border-strong);
    border-radius: 4px;
    cursor: pointer;
    transform: translateY(calc(-100% - 12px));
  }

  .skip-link:focus {
    transform: none;
  }

  .content-area.edit-mode {
    overflow: hidden;
  }

  .sidebar-backdrop,
  .review-panel-backdrop,
  .outline-backdrop {
    display: none;
    border: none;
    padding: 0;
    cursor: default;
  }

  /* A light ink wash: enough to show the page is set aside, not a grey
     sheet over it. */
  @media (max-width: 600px) {
    .sidebar-backdrop,
    .review-panel-backdrop,
    .outline-backdrop {
      display: block;
      position: fixed;
      top: var(--topbar-height);
      left: 0;
      right: 0;
      bottom: 0;
      z-index: 140;
      background: color-mix(in srgb, var(--ink) 12%, transparent);
    }
  }

  .error-state {
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    height: 100%;
    gap: 8px;
    text-align: center;
    padding: 32px;
    color: var(--ink-dim);
  }

  .error-title {
    font-family: var(--font-body);
    font-size: var(--font-size-body);
    font-weight: 600;
    color: var(--ink);
    margin: 0;
  }

  .error-body {
    font-family: var(--font-body);
    font-size: var(--font-size-small);
    margin: 0;
  }

  .error-doc-id {
    font-family: var(--font-mono);
    font-size: var(--font-size-small);
    color: var(--ink-faint);
    margin: 4px 0 0;
    overflow-wrap: anywhere;
  }

  .retry-button {
    margin-top: 12px;
    padding: 6px 18px;
    font-family: var(--font-body);
    font-size: var(--font-size-small);
    color: var(--accent-on-tint);
    background: var(--accent-bg);
    border: 1px solid var(--accent-dim);
    border-radius: 4px;
    cursor: pointer;
  }

  a.retry-button {
    text-decoration: none;
  }

  .retry-button:hover {
    background: var(--accent-bg-strong);
  }

  .retry-button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
</style>
