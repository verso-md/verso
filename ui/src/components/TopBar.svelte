<script lang="ts">
  import { tick, untrack } from 'svelte';
  import { get, type Writable } from 'svelte/store';
  import { generate } from 'lean-qr';
  import { toSvg } from 'lean-qr/extras/svg';
  import { doc, workspaceDocs, sidebarOpen, connectionStatus, outlinePaneOpen, viewMode, reviewPanelOpen, syncStatus, editMode, isDirty, effectiveIdentity, editorContent, savingContent, editorDraftOrigin, editorDraftKey, revisions, contributors, pushToast, diffRevisions, editorBaseRev, editorBaseContent, editorUnconfirmedSave, diskChanged, markDiskChanged, docEventGeneration, currentDocId, selectedRevision, titleHeadingInView, modeSwitchAnchor, savesSettling } from '../lib/stores';
  import { captureModeSwitchAnchor } from '../lib/modeSwitchAnchor';
  import { clearRevisionSelection, liveDocument } from '../lib/revisionView';
  import { postPush, getDoc, AuthorChangedError, HttpError, NoRemoteError, DiskConflictError } from '../lib/api';
  import type { SaveMerge, CommitDocResponse, DiskConflictReason } from '../lib/api';
  import { isSameSave, mayHaveSaved, savedRevision, sendAgain, sendSave, type UnconfirmedSave } from '../lib/unconfirmedSave';
  import { loadCommittedHead } from '../lib/committedHead';
  import { taskSaved, taskToggles } from '../lib/taskSaving';
  import { chronologicalOrder } from '../lib/diffOrder';
  import { overlapToast } from '../lib/overlap';
  import { hideWhenSqueezed, topBarTitleParts } from '../lib/topBarTitle';
  import { homeButton, isDaemonList, IS_HOME_PAGE } from '../lib/localNav';
  import { IS_VSO_PUB } from '../lib/vsoPub';
  import { editBlockedReason, isOffline, saveFailure, saveState, savedMessage, visibleControls, SAVE_FAILED_OFFLINE, SAVE_OFFLINE_REASON, type SaveFailure } from '../lib/docControls';
  import { draftKey, draftDocKeys, draftDocPath, tabDraftKey, listDrafts, releaseAdopted, draftVersion, loadDraft, saveDraft, clearDraft, restorableDraft, draftPersisted, DRAFT_KEPT_MESSAGE, DRAFT_UNSTORED_MESSAGE, type EditDraft } from '../lib/editDraft';
  import IdentityForm from './IdentityForm.svelte';
  import IdentityNote from './IdentityNote.svelte';
  import HelpButton from './HelpButton.svelte';
  import { focusPanel, type PanelName } from '../lib/panelFocus';

  const isVsoPub = IS_VSO_PUB;
  // A hosted server injects __VERSO_API__ into every document it serves, so this
  // also covers servers other than vso.pub. There the filename is the document ID,
  // which means nothing to a reader.
  const isHosted = isVsoPub || !!window.__VERSO_API__;
  const hostedDocId = window.__VERSO_API__?.match(/^\/d\/([^/]+)/)?.[1] ?? null;
  const onHomePage = IS_HOME_PAGE;
  // The hosted landing page (/) is served as the seeded "index" document.
  // Its link is the site root, not something to share.
  const onLanding = hostedDocId === 'index';
  // Locally, only when there is something else to go to. On vso.pub the
  // verso mark is Home instead.
  let home = $derived(homeButton({ vsoPub: isVsoPub, hosted: isHosted || window.__VERSO_MODE__ === 'home', daemon: isDaemonList($workspaceDocs), docCount: $workspaceDocs.length }));

  let linkCopied = $state(false);
  // Screen-reader text for the share result. Cleared at the start of every
  // share so a repeated "Link copied" is a new change and gets re-announced.
  let shareStatus = $state('');
  let linkCopiedTimeout: ReturnType<typeof setTimeout> | null = null;
  let pushing = $state(false);
  let shareError = $state<string | null>(null);
  let shareErrorTimeout: ReturnType<typeof setTimeout> | null = null;
  // The document has no remote yet: explain how to share rather than show an error.
  let notShared = $state(false);
  let shareCmdCopy = $state<'idle' | 'copied' | 'failed'>('idle');
  let shareCmdCopiedTimeout: ReturnType<typeof setTimeout> | null = null;
  // Set from the server's no_remote response, which knows the document's path.
  // The fallback keeps the required file argument visible as a placeholder.
  let shareCommand = $state('verso share <file.md>');
  let shareInfoPopover: HTMLDivElement | null = $state(null);
  let shareButton: HTMLButtonElement | null = $state(null);
  let showQR = $state(false);
  let helpOpen = $state(false);
  let qrUrl = $state('');
  // Whether qrUrl made it onto the clipboard; the popover says so (or asks
  // the user to copy it by hand) for as long as it stays open.
  let qrCopied = $state(false);
  // The URL is shown truncated in the middle: the start ellipsizes, the tail
  // (the document ID) stays visible. Both halves together are the full URL,
  // so selecting and copying it still gets all of it.
  const URL_TAIL_CHARS = 14;
  let qrUrlHead = $derived(qrUrl.slice(0, Math.max(0, qrUrl.length - URL_TAIL_CHARS)));
  let qrUrlTail = $derived(qrUrl.slice(Math.max(0, qrUrl.length - URL_TAIL_CHARS)));
  // Locally, Share pushes the document before handing out its link; the
  // popover says so, since the reader only asked for a link.
  let qrStatus = $derived(
    isHosted
      ? (qrCopied ? 'Link copied' : 'Copy this link')
      : (qrCopied ? 'Pushed · link copied' : 'Pushed · copy this link'),
  );
  let qrContainer: HTMLDivElement | null = $state(null);
  let qrTimeout: ReturnType<typeof setTimeout> | null = null;

  let saving = $state(false);
  // Save opens a popover: the identity form when there's no identity yet,
  // then the optional commit message.
  let savePrompt = $state<'identity' | 'message' | null>(null);
  let commitMessage = $state('');
  // Whether the identity prompt was opened by a blur autosave.
  let pendingAutoSave = false;
  // A blur autosave skipped while offline, to run on reconnect.
  let autoSaveWaiting = false;
  let commitMessageEl: HTMLInputElement | undefined = $state();
  let saveButton: HTMLButtonElement | undefined = $state();

  // A message typed for one document doesn't carry over to the next.
  $effect(() => {
    void $currentDocId;
    commitMessage = '';
  });

  $effect(() => {
    // preventScroll: keep the editor where it is.
    commitMessageEl?.focus({ preventScroll: true });
  });
  // A failed save, in plain words (see saveFailure), with the commit
  // message it was sent with so Retry sends the same one. Stays up until
  // dismissed, retried, or the edit ends: it carries an action.
  let saveError = $state<(SaveFailure & { commitMessage: string }) | null>(null);
  let retryButton: HTMLButtonElement | undefined = $state();
  let dismissButton: HTMLButtonElement | undefined = $state();
  // A save that failed offline, to run again once the connection is back:
  // its commit message, and the editor it came from (no other may inherit it).
  let retryWhenBack: { message: string; origin: string | null } | null = null;
  // A save the local server refused because the file changed on disk in a
  // way that overlaps the edit. The editor keeps its text; the user picks
  // Overwrite (save again over what is on disk) or Reload (take the disk).
  // `text`, `baseRev` and `baseContent` are what the refused save sent, kept
  // for Overwrite even if the editor has closed since (a blur save as "read"
  // was clicked, which also resets the editor's base revision).
  let diskConflict = $state<{
    content: string; text: string; baseRev: string | null; baseContent: string | null;
    key: string; origin: string | null;
    message: string; reason: DiskConflictReason;
  } | null>(null);
  let diskConflictEl: HTMLDivElement | undefined = $state();
  $effect(() => { diskConflictEl?.focus({ preventScroll: true }); });
  // A conflict for one document doesn't carry over to the next.
  $effect(() => {
    void $currentDocId;
    diskConflict = null;
  });
  // Nor to another editor: once Edit is reopened, the new editor holds the
  // text (restored from the draft) and its own baseline, which an Overwrite
  // of the old editor's snapshot couldn't move on. Kept while no editor is
  // open, so a conflict from a blur save on leaving edit mode can be settled.
  $effect(() => {
    const origin = $editorDraftOrigin;
    if (origin !== null && diskConflict !== null && diskConflict.origin !== origin) diskConflict = null;
  });
  let editToggle: HTMLButtonElement | undefined = $state();

  /**
   * Where focus goes when the conflict popover closes: Save if it can be
   * used, else the editor, else the Edit toggle (Read mode, after a blur
   * save closed the editor).
   */
  function focusAfterConflict() {
    if (get(editMode)) {
      if (!save.disabled && saveButton) { saveButton.focus({ preventScroll: true }); return; }
      const editor = document.querySelector<HTMLElement>('.source-editor .cm-content');
      if (editor) { editor.focus({ preventScroll: true }); return; }
    }
    editToggle?.focus({ preventScroll: true });
  }
  // Quiet confirmation after a save ("Saved · revision abc12345").
  let savedNotice = $state<string | null>(null);
  let savedNoticeTimeout: ReturnType<typeof setTimeout> | null = null;

  // A confirmation for one document doesn't carry over to the next.
  $effect(() => {
    void $currentDocId;
    clearSavedNotice();
    // A skipped autosave, or a failed save, belongs to the edit it came from.
    autoSaveWaiting = false;
    saveError = null;
    retryWhenBack = null;
  });

  function clearSavedNotice() {
    savedNotice = null;
    if (savedNoticeTimeout !== null) { clearTimeout(savedNoticeTimeout); savedNoticeTimeout = null; }
  }

  function showSavedNotice(revId: string | null, merged: 'disk' | 'revisions' | null = null) {
    clearSavedNotice();
    savedNotice = savedMessage(revId, merged);
    savedNoticeTimeout = setTimeout(() => { savedNotice = null; savedNoticeTimeout = null; }, 5000);
  }

  // Ticked task-list items are saved on their own (see taskSaving.ts).
  const taskSave = taskToggles.state;
  const savingTicks = $derived($taskSave.saving);
  // "Saved" once nothing is left to save: an earlier batch's mustn't show beside a
  // later one's failure.
  $effect(() => {
    if (savingTicks) {
      untrack(clearSavedNotice);
      return;
    }
    const save = $taskSaved;
    if (!save) return;
    untrack(() => {
      taskSaved.set(null);
      showSavedNotice(save.revId);
    });
  });
  // Where focus was before it moved into the ticks' identity prompt.
  let beforeTaskIdentity: HTMLElement | null = null;

  function noteTaskIdentityFocus(e: FocusEvent & { currentTarget: HTMLElement }) {
    const from = e.relatedTarget;
    if (from instanceof HTMLElement && !e.currentTarget.contains(from)) beforeTaskIdentity = from;
  }

  function closeTaskIdentity(dismissed: boolean) {
    taskToggles.identityAnswered(dismissed);
    beforeTaskIdentity?.focus({ preventScroll: true });
    beforeTaskIdentity = null;
  }

  $effect(() => {
    if (showQR && qrContainer && qrUrl) {
      try {
        // Modules take the container's text color (see .qr-container).
        qrContainer.replaceChildren(toSvg(generate(qrUrl), document, { on: 'currentColor' }));
      } catch (error) {
        console.error('[verso] Failed to generate QR code', error);
        showQR = false;
      }
    }
  });

  // The share button is disabled while pushing, so it loses focus; move focus
  // into the popover so keyboard users land on it and Escape dismisses it.
  $effect(() => {
    if (notShared && shareInfoPopover) shareInfoPopover.focus();
  });

  $effect(() => {
    return () => {
      if (linkCopiedTimeout !== null) clearTimeout(linkCopiedTimeout);
      if (shareErrorTimeout !== null) clearTimeout(shareErrorTimeout);
      if (shareCmdCopiedTimeout !== null) clearTimeout(shareCmdCopiedTimeout);
      if (qrTimeout !== null) clearTimeout(qrTimeout);
      if (savedNoticeTimeout !== null) clearTimeout(savedNoticeTimeout);
    };
  });

  // The editor always starts from HEAD and saves against it, so starting an
  // edit while an older revision is on screen would edit text the reader
  // isn't looking at. Require going back to latest first.
  let viewingFixedRevision = $derived($selectedRevision !== null);
  // Saving needs the server, so don't start an edit that can't be saved.
  // An edit already open stays open, keeping its unsaved text.
  let offline = $derived(isOffline($connectionStatus));
  let editBlockReason = $derived(editBlockedReason({ editMode: $editMode, viewingFixedRevision, offline }));
  let editBlocked = $derived(editBlockReason !== null);
  let save = $derived(saveState({ editMode: $editMode, saving, dirty: $isDirty, offline }));
  // Read-only documents (the hosted landing page, spec, install guide) show
  // only the controls that do something there.
  let controls = $derived(visibleControls($doc?.read_only ?? false));

  // The title shows only once the H1 below has scrolled away, so the bar
  // doesn't repeat it. See topBarTitleParts for the full rules.
  let titleParts = $derived(
    $doc
      ? topBarTitleParts({
          title: $doc.title,
          filename: $doc.filename,
          hosted: isHosted,
          hostedDocId,
          titleHeadingInView: $titleHeadingInView,
          reading: $viewMode === 'doc' && !$editMode,
        })
      : { showTitle: false, showFilename: false }
  );
  let showTitle = $derived(titleParts.showTitle);
  let showFilename = $derived(titleParts.showFilename);
  // Before the doc loads, .topbar-left shows a plain "verso".
  let showLeft = $derived(!$doc || showTitle || showFilename);

  /**
   * This tab's draft slot for the open document: the one the editor chose
   * when it mounted (the workspace list may have loaded since).
   */
  function openDocDraftKey(): string {
    return get(editorDraftKey) ?? tabDraftKey(draftKey(window.__VERSO_API__, draftDocPath(get(currentDocId), get(workspaceDocs), get(doc)?.path), get(doc)?.filename ?? ''));
  }

  // Unsaved edits left in a draft (see editDraft.ts) while reading: shown as
  // the unsaved-changes dot, so leaving edit mode or reloading doesn't hide them.
  // Compared with the latest text: while an old revision is on screen,
  // `$doc.content` is that revision's, and a draft matching it (a revert)
  // is still unsaved.
  let readingDraft = $derived.by(() => {
    if ($editMode || $doc === null || ($doc.read_only ?? false)) return false;
    void $draftVersion;
    const head = $doc.head;
    const latest = $selectedRevision !== null ? ($liveDocument?.content ?? $doc.content) : $doc.content;
    return listDrafts(draftDocKeys(window.__VERSO_API__, $currentDocId, $workspaceDocs, $doc.filename, $doc.path))
      .some(({ draft }) => restorableDraft(draft, head, latest) !== null);
  });

  /** How long opening the editor waits for ticked items to be saved. */
  const TICKS_BEFORE_EDIT_MS = 5000;
  let enteringEdit = false;

  async function toggleEdit() {
    if (editBlockReason !== null) {
      // Tooltips don't reach touch or screen-reader users; say it out loud.
      pushToast(editBlockReason);
      return;
    }
    if (!$editMode) {
      if (enteringEdit) return;
      // The editor starts from the text as it is: ticks still being saved go in
      // first. Not those waiting for the reader's name; the prompt stays up.
      const docId = $currentDocId;
      enteringEdit = true;
      try {
        await taskToggles.saveOpen(TICKS_BEFORE_EDIT_MS);
      } finally {
        enteringEdit = false;
      }
      // Meanwhile the reader may have gone elsewhere, or editing become impossible.
      // No document: a linked revision is loading.
      if ($doc === null || $currentDocId !== docId || $viewMode !== 'doc' || ($doc.read_only ?? false)) return;
      if ($editMode || editBlockReason !== null) return;
      // Cancel a history click still loading, so its old content can't land
      // under the editor after it mounts.
      clearRevisionSelection();
    }
    // The view being left is unmounted by the switch; note the place in it
    // first, for the one mounting to open at.
    modeSwitchAnchor.set(captureModeSwitchAnchor(!$editMode, $doc?.content ?? ''));
    editMode.update(v => !v);
  }

  $effect(() => {
    if (offline || !autoSaveWaiting) return;
    autoSaveWaiting = false;
    if (get(editMode) && get(isDirty)) untrack(() => triggerSave(true));
  });

  $effect(() => {
    function onSaveRequest(e: Event) {
      if (!get(editMode)) return;
      triggerSave((e as CustomEvent<{ auto?: boolean } | null>).detail?.auto === true);
    }
    window.addEventListener('verso:save-request', onSaveRequest);
    return () => window.removeEventListener('verso:save-request', onSaveRequest);
  });

  $effect(() => {
    if (!$editMode) {
      autoSaveWaiting = false;
      savePrompt = null;
      saveError = null;
      retryWhenBack = null;
      commitMessage = '';
    }
  });

  // A save that failed offline promised to go through once back. The live
  // connection coming back is the usual sign; the browser's `online` event
  // covers a drop too short for the socket to notice.
  function retryIfBack() {
    // A connected socket, not just the browser's `online`: right after a
    // drop the socket may still be reconnecting, and a save sent then would
    // fail as "unreachable" and lose this retry.
    if (retryWhenBack === null || get(connectionStatus) !== 'connected' || !navigator.onLine || saving) return;
    // The user is in the middle of a save of their own.
    if (savePrompt !== null) return;
    const { message, origin } = retryWhenBack;
    retryWhenBack = null;
    if (origin === null || get(editorDraftOrigin) !== origin) return;
    // Through retrySave, so focus on Retry or Dismiss moves to the editor
    // before the popover goes.
    if (get(editMode) && get(isDirty)) untrack(() => retrySave(message));
  }

  $effect(() => {
    // Only the connection coming back triggers this, not what the retry reads.
    if ($connectionStatus === 'connected') untrack(retryIfBack);
  });

  $effect(() => {
    window.addEventListener('online', retryIfBack);
    return () => window.removeEventListener('online', retryIfBack);
  });

  /**
   * Close the save error, returning focus to the Save button if it was
   * inside. Also calls off the save once back: the edits stay unsaved (and
   * in the draft) until the user saves them.
   */
  function dismissSaveError() {
    const hadFocus = !!document.activeElement?.closest('.save-wrapper .error-popover');
    saveError = null;
    retryWhenBack = null;
    // A blur save waiting for the connection is called off too.
    autoSaveWaiting = false;
    if (hadFocus) focusAfterSaveError();
  }

  /** Save if it can take focus (it is disabled while offline), else the editor. */
  function focusAfterSaveError() {
    if (saveButton && !saveButton.disabled) saveButton.focus({ preventScroll: true });
    else document.querySelector<HTMLElement>('.source-editor .cm-content')?.focus({ preventScroll: true });
  }

  /**
   * Retry from the error popover. The popover (and the focused Retry) goes
   * away as the save starts; hand focus back to the editor rather than let
   * it fall to the page.
   */
  function retrySave(message: string) {
    if (document.activeElement?.closest('.save-wrapper .error-popover')) {
      document.querySelector<HTMLElement>('.source-editor .cm-content')?.focus({ preventScroll: true });
    }
    doSave(message);
  }

  function handleSaveErrorKeydown(e: KeyboardEvent) {
    if (e.key !== 'Escape' || e.isComposing) return;
    e.preventDefault();
    dismissSaveError();
  }

  /** Open or close a side panel from its toggle; opening moves focus into it. */
  async function togglePanel(name: PanelName, store: Writable<boolean>) {
    const opening = !get(store);
    store.set(opening);
    if (!opening) return;
    await tick();
    focusPanel(name);
  }

  function backToTop(event: MouseEvent) {
    const prefersReducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)').matches;
    // The button goes away once the H1 is back in view. Hand keyboard focus
    // to the H1 so it doesn't fall back to <body>.
    if (document.activeElement === event.currentTarget) {
      const h1 = document.querySelector<HTMLElement>('.content-area .prose h1');
      if (h1) {
        if (!h1.hasAttribute('tabindex')) h1.setAttribute('tabindex', '-1');
        h1.focus({ preventScroll: true });
      }
    }
    history.replaceState(null, '', window.location.pathname + window.location.search);
    (document.querySelector('.content-area') as HTMLElement | null)?.scrollTo({
      top: 0,
      behavior: prefersReducedMotion ? 'auto' : 'smooth'
    });
  }

  async function copyShareLink() {
    if (pushing) return;
    // A second click on share closes the "Not shared yet" popover rather than
    // re-requesting (which would just reopen it).
    if (notShared) {
      closeNotShared();
      return;
    }
    pushing = true;
    helpOpen = false;
    shareError = null;
    shareStatus = '';
    if (shareErrorTimeout !== null) { clearTimeout(shareErrorTimeout); shareErrorTimeout = null; }
    dismissNotShared();
    await tick();
    // Clear any stale QR from a previous share so it can't reappear after an error auto-clears
    showQR = false;
    qrUrl = '';
    if (qrTimeout !== null) { clearTimeout(qrTimeout); qrTimeout = null; }
    // The bar stays put across navigation: a result that lands after the
    // reader opened another document belongs to the old one.
    const docId = get(currentDocId);
    const stale = () => get(currentDocId) !== docId;
    try {
      const { url } = await postPush(docId);
      if (stale()) return;
      qrCopied = false;
      try {
        await navigator.clipboard.writeText(url);
        linkCopied = true;
        qrCopied = true;
        shareStatus = isHosted ? 'Link copied' : 'Pushed to the remote, link copied';
        if (linkCopiedTimeout !== null) clearTimeout(linkCopiedTimeout);
        linkCopiedTimeout = setTimeout(() => {
          linkCopied = false;
          shareStatus = '';
          linkCopiedTimeout = null;
        }, 1500);
      } catch {
        // Clipboard unavailable — still show QR so user can scan
      }
      qrUrl = url;
      showQR = true;
      if (qrTimeout !== null) clearTimeout(qrTimeout);
      qrTimeout = setTimeout(() => {
        showQR = false;
        qrTimeout = null;
      }, 8000);
    } catch (err) {
      if (stale()) return;
      if (err instanceof NoRemoteError) {
        shareCommand = err.command ?? 'verso share <file.md>';
        notShared = true;
        return;
      }
      shareError = err instanceof Error ? err.message : String(err);
      shareStatus = 'Share failed';
      if (shareErrorTimeout !== null) clearTimeout(shareErrorTimeout);
      shareErrorTimeout = setTimeout(() => {
        shareError = null;
        shareStatus = '';
        shareErrorTimeout = null;
      }, 8000);
    } finally {
      pushing = false;
    }
  }

  // Keyboard users can't click-select, so focusing the URL selects it.
  function selectContents(e: FocusEvent) {
    const range = document.createRange();
    range.selectNodeContents(e.currentTarget as Node);
    const sel = window.getSelection();
    sel?.removeAllRanges();
    sel?.addRange(range);
  }

  function cancelQRTimeout() {
    if (qrTimeout !== null) {
      clearTimeout(qrTimeout);
      qrTimeout = null;
    }
  }

  function dismissQR() {
    showQR = false;
    cancelQRTimeout();
  }

  function dismissNotShared() {
    notShared = false;
    shareCmdCopy = 'idle';
    if (shareCmdCopiedTimeout !== null) { clearTimeout(shareCmdCopiedTimeout); shareCmdCopiedTimeout = null; }
  }

  /** User-initiated close (Escape, backdrop): the focused popover is removed,
   *  so hand focus back to the share button instead of letting it fall to body. */
  function closeNotShared() {
    dismissNotShared();
    shareButton?.focus();
  }

  async function copyShareCommand() {
    try {
      await navigator.clipboard.writeText(shareCommand);
      shareCmdCopy = 'copied';
    } catch {
      // Clipboard unavailable (e.g. a non-secure origin) — say so; the command
      // is still on screen to copy by hand.
      shareCmdCopy = 'failed';
    }
    if (shareCmdCopiedTimeout !== null) clearTimeout(shareCmdCopiedTimeout);
    shareCmdCopiedTimeout = setTimeout(() => {
      shareCmdCopy = 'idle';
      shareCmdCopiedTimeout = null;
    }, shareCmdCopy === 'failed' ? 2500 : 1500);
  }

  function handleShareKeydown(e: KeyboardEvent) {
    if (e.key === 'Escape') {
      if (showQR) dismissQR();
      if (shareError !== null) shareError = null;
      if (notShared) dismissNotShared();
    }
  }

  function triggerSave(auto = false) {
    if (saving) return;
    if (!get(isDirty)) return;
    if (offline) {
      // A blur save waits quietly (the Save button already says why) and
      // runs once the connection is back.
      if (auto) autoSaveWaiting = true;
      else if (savePrompt !== null) {
        // The prompt stays open with its message; saving is one click once
        // back. Nothing is queued, so Cancel really cancels.
        pushToast(SAVE_OFFLINE_REASON);
      } else {
        // An explicit save goes through, with the default message, once
        // back. Shown as the offline error, so Dismiss can call it off.
        retryWhenBack = { message: '', origin: get(editorDraftOrigin) };
        saveError = { message: SAVE_FAILED_OFFLINE, retry: true, retryOnReconnect: true, commitMessage: '' };
        // Into the popover, so Escape reaches it. The editor's blur skips
        // the autosave for focus moving into a save popover.
        void tick().then(() => retryButton?.focus({ preventScroll: true }));
      }
      return;
    }
    // ⌘S with the message prompt open confirms it.
    if (savePrompt === 'message') { doSave(commitMessage); return; }
    // A save started by hand replaces one waiting for the connection.
    if (!auto) retryWhenBack = null;
    // Clear any prior error before starting a new attempt so the error
    // popover doesn't overlap with the save prompt or a new in-progress save.
    saveError = null;
    if (!get(effectiveIdentity)) {
      pendingAutoSave = auto;
      savePrompt = 'identity';
      return;
    }
    // Saving on editor blur doesn't interrupt with the message prompt; it
    // commits with the default message, as before.
    if (auto) { doSave(''); return; }
    savePrompt = 'message';
  }

  function handleCommitMessageKeydown(e: KeyboardEvent) {
    if (e.key === 'Enter' && !e.isComposing) {
      e.preventDefault();
      doSave(commitMessage);
    }
  }

  /** Close the save prompt, returning focus to the Save button. */
  function closeSavePrompt() {
    savePrompt = null;
    saveButton?.focus({ preventScroll: true });
  }

  function handleSavePromptKeydown(e: KeyboardEvent) {
    // IdentityForm handles (and marks) Escape in its own inputs.
    if (e.key !== 'Escape' || e.isComposing || e.defaultPrevented) return;
    e.preventDefault();
    closeSavePrompt();
  }

  /**
   * Commit the editor content with `message` (blank: the server's default).
   * `overwrite` is set after a conflict: `disk` is the file content the user
   * chose to save `text` over, and the rest is what the refused save sent.
   * Otherwise the editor's text is saved, checked against its baseline.
   */
  async function doSave(
    message: string,
    overwrite?: {
      disk: string; text: string; baseRev: string | null; baseContent: string | null;
      key: string; origin: string | null;
    },
  ) {
    if (saving) return;
    if (offline) {
      // The connection dropped while the message prompt was open. Keep the
      // prompt (and the typed message) so the save is one click once back.
      pushToast(SAVE_OFFLINE_REASON);
      return;
    }
    const identity = get(effectiveIdentity);
    if (!identity) { pendingAutoSave = false; savePrompt = 'identity'; return; }
    const content = overwrite?.text ?? get(editorContent);
    if (content === null) return;
    let baseRev = overwrite ? overwrite.baseRev : get(editorBaseRev) ?? get(doc)?.head ?? null;
    // Only the local server has a file on disk to check against.
    let baseContent = isHosted ? null : overwrite ? overwrite.baseContent : get(editorBaseContent);
    // A disk change reported while this save runs isn't covered by it.
    const diskChangeAtStart = get(diskChanged);
    // A completion that lands after navigating to another document belongs
    // to the old one and must not touch the new one's editor or stores.
    const docId = get(currentDocId);
    const stale = () => get(currentDocId) !== docId;
    // An Overwrite keeps the refused save's draft slot and editor: if that
    // editor closed meanwhile, the draft it left still gets its base moved on.
    const key = overwrite ? overwrite.key : openDocDraftKey();
    let origin = overwrite ? overwrite.origin : get(editorDraftOrigin);
    // The unanswered save the editor or its draft has now.
    let unconfirmed = overwrite ? null : get(editorUnconfirmedSave);
    // Whether the editor that started this save is still the one mounted.
    // If it closed, another (with a restored draft of its own) may be open
    // now: this save's baseline and base revision aren't that one's. Unless it
    // restored this one's draft, with its unanswered save: then it goes on for it.
    const sameEditor = () => {
      const open = get(editorDraftOrigin);
      if (open === null) return false;
      if (open !== origin && get(editorDraftKey) === key && isSameSave(get(editorUnconfirmedSave), unconfirmed)) origin = open;
      return open === origin;
    };
    // Change the draft this save's editor left when it closed. False if it is still
    // open (it writes its own draft) or left none.
    const updateLeftDraft = (change: Partial<EditDraft>): boolean => {
      const left = loadDraft(key);
      if (sameEditor() || !left) return false;
      // An editor that restored the draft can have closed too, leaving its own.
      if ((origin === null || left.origin !== origin) && !isSameSave(left.unconfirmedSave, unconfirmed)) return false;
      const d = { ...left, ...change };
      saveDraft(key, d.content, d.baseRev, d.savedAt, d.origin, d.adoptedFrom, d.baseContent, d.unconfirmedSave);
      return true;
    };
    // Keep `save` until it is answered (null: it was), with the text it came from.
    const setUnconfirmed = (save: UnconfirmedSave | null) => {
      if (sameEditor()) editorUnconfirmedSave.set(save);
      else updateLeftDraft({ unconfirmedSave: save ?? undefined });
      unconfirmed = save;
    };
    saving = true;
    saveError = null;
    retryWhenBack = null;
    savingContent.set(content);
    savesSettling.update(n => n + 1);
    // Whether reconcileHead took over settling this save.
    let reconciling = false;
    // Whether the server took the save: a later error isn't a failed save.
    let posted = false;
    savePrompt = null;
    diskConflict = null;
    try {
      // First an earlier save whose answer was lost: if it was made, this text goes on top.
      const earlier = unconfirmed;
      // The revision that holds the text once it is saved, as far as known.
      let savedAs: string | null = null;
      let result: CommitDocResponse | null | 'not saved' = 'not saved';
      if (earlier) {
        const again = await sendAgain(earlier, docId, setUnconfirmed);
        if (again !== 'not saved' && earlier.content === content) {
          result = again.result;
          savedAs = again.rev;
        } else if (again !== 'not saved') {
          const earlierBase = baseRev;
          baseRev = again.rev ?? baseRev;
          baseContent = isHosted ? null : earlier.content;
          if (sameEditor()) {
            window.dispatchEvent(new CustomEvent('verso:earlier-saved', { detail: earlier.content }));
            editorBaseRev.set(baseRev);
          } else {
            updateLeftDraft({ baseRev, baseContent: earlier.content });
          }
          // Say so if it was merged only now and replaced someone's text.
          if (again.result?.merge && !stale()) void reconcileHead(again.result, earlierBase);
        }
      }
      if (result === 'not saved') {
        const save = {
          content, baseRev, baseContent, message, overwriteDisk: overwrite?.disk,
          identity: { id: identity.id, name: identity.name, email: identity.email, configured: identity.configured },
        };
        setUnconfirmed(save);
        try {
          result = await sendSave(save, docId);
          if (result) savedAs = savedRevision(result);
        } catch (err) {
          if (!mayHaveSaved(err)) setUnconfirmed(null);
          throw err;
        }
      }
      posted = true;
      // The editor may be gone by now (a blur save as "read" is clicked), and
      // with it the listener that clears the draft. A draft of exactly this
      // text is saved; one with more typed since stays.
      const left = loadDraft(key);
      if (left?.content === content) {
        releaseAdopted(left.adoptedFrom);
        clearDraft(key);
      } else if (savedAs !== null && updateLeftDraft({
        baseRev: savedAs, baseContent: content, savedAt: Date.now(), adoptedFrom: undefined, unconfirmedSave: undefined,
      })) {
        // Text typed after this save started, left in the draft when its
        // editor closed (the editor would otherwise do this itself). It now
        // descends from the save's revision; keeping the old base would
        // merge from too far back and could undo edits made since. Its base
        // text is what this save sent, which after a disk merge is less than
        // the new revision holds. The save committed whatever it was copied
        // from, too.
        releaseAdopted(left?.adoptedFrom);
      }
      if (stale()) return;
      if (message && commitMessage === message) commitMessage = '';
      // Always sync the dirty baseline, even when the server reports no changes
      // (e.g. after content canonicalization that makes client and server match).
      if (sameEditor()) {
        editorUnconfirmedSave.set(null);
        window.dispatchEvent(new CustomEvent('verso:saved', { detail: content }));
      }
      if (savedAs !== null && sameEditor()) {
        // The editor now holds the saved content (plus anything typed since),
        // which the client revision holds exactly.
        editorBaseRev.set(savedAs);
      }
      // Saving commits a revision but stays in edit mode on purpose: it's a
      // checkpoint (a blur autosave must not yank the editor away either).
      // "read" leaves. Say what was saved, quietly.
      showSavedNotice(result?.rev_id ?? null, result?.disk_merged ? 'disk' : result?.merge?.merged ? 'revisions' : null);
      if (result !== null && sameEditor() && get(diskChanged) === diskChangeAtStart) markDiskChanged(false);
      // Runs on "no changes" too: a retried save whose first response was lost
      // gets "no changes" while HEAD holds the merged result.
      reconciling = true;
      void reconcileHead(result, baseRev).finally(() => savesSettling.update(n => n - 1));
    } catch (err) {
      // "read" was clicked while this save ran, so the editor held back its
      // "kept" notice. The text is still in the draft; say so now.
      if (get(editorContent) === null && loadDraft(key)?.content === content) {
        pushToast(draftPersisted(key) ? DRAFT_KEPT_MESSAGE : DRAFT_UNSTORED_MESSAGE, 8000);
      }
      if (posted) {
        console.error('[verso] Error after save', err);
      } else if (err instanceof DiskConflictError) {
        if (!stale()) diskConflict = { content: err.content, text: content, baseRev, baseContent, key, origin, message, reason: err.reason };
      } else if (err instanceof HttpError && err.status === 409 && !(err instanceof AuthorChangedError)) {
        pushToast('Merge conflict — reload the page to resolve', 8000);
      } else if (stale() || !sameEditor() || !get(editMode)) {
        // The editor this save came from is gone (another document, or
        // closed and reopened): its error and commit message don't belong
        // to whatever is open now. The draft toast above covers the text.
        console.error('[verso] Save failed', err);
      } else {
        console.error('[verso] Save failed', err);
        const failure = saveFailure(err, { online: navigator.onLine, connection: get(connectionStatus) });
        saveError = { ...failure, commitMessage: message };
        if (failure.retryOnReconnect) retryWhenBack = { message, origin };
        // Focus was on the prompt's Save button, which is gone now; put it
        // on Retry (or Dismiss, when there's nothing to retry) rather than
        // let it fall to the page. A blur save leaves focus wherever the
        // user moved it.
        if (document.activeElement === null || document.activeElement === document.body) {
          void tick().then(() => (failure.retry ? retryButton : dismissButton)?.focus({ preventScroll: true }));
        }
      }
    } finally {
      saving = false;
      savingContent.set(null);
      if (!reconciling) savesSettling.update(n => n - 1);
    }
  }

  /** Show what HEAD holds after a save, and say so if the save discarded someone's text. */
  async function reconcileHead(result: CommitDocResponse | null, baseRev: string | null) {
    if ((await loadCommittedHead(result)) === false) return;
    if (result?.merge && baseRev) notifyOverlap(result.merge, result.rev_id, baseRev);
  }

  /**
   * Last-writer-wins discarded one side of a merged save: the edits that
   * overlapped (spec §8.3.5), or all of them (§8.2.1). The discarded text
   * stays in `lww_loser`; offer a diff of it against the new HEAD.
   */
  function notifyOverlap(merge: SaveMerge, head: string, baseRev: string) {
    const toast = overlapToast(merge, head, baseRev, get(revisions), get(contributors));
    if (!toast) return;
    pushToast(toast.message, 12000, {
      label: toast.actionLabel,
      run: () => {
        if (get(isDirty)) {
          if (!window.confirm('Discard unsaved changes?')) return;
          // Leaving edit mode would otherwise keep them as a draft.
          clearDraft(openDocDraftKey());
          isDirty.set(false);
        }
        sidebarOpen.set(true);
        viewMode.set('diff');
        diffRevisions.set(chronologicalOrder(toast.loser, head, get(revisions)));
      },
    }, toast.agent);
  }

  /** Conflict choice: save the editor's text over what is on disk. */
  function overwriteDisk() {
    const conflict = diskConflict;
    if (!conflict) return;
    diskConflict = null;
    doSave(conflict.message, {
      disk: conflict.content, text: conflict.text, baseRev: conflict.baseRev, baseContent: conflict.baseContent,
      key: conflict.key, origin: conflict.origin,
    });
  }

  /** Conflict choice: discard the editor's unsaved text and load the file. */
  async function reloadFromDisk() {
    // The draft may be the only copy of these edits; ask before dropping
    // it. Cancel leaves the conflict open.
    if (!window.confirm('Discard your unsaved edits and load the file from disk? Your edits can’t be recovered.')) return;
    diskConflict = null;
    const docId = get(currentDocId);
    // App uses a `doc` event that arrived during the fetch instead.
    const generation = get(docEventGeneration);
    // What Reload discards: this editor's text (or, with none open, the
    // draft). If another editor opened or the text changed during the
    // fetch, the user kept editing; that text isn't what they chose to drop.
    const origin = get(editorDraftOrigin);
    const text = get(editorContent);
    try {
      const fresh = await getDoc(docId);
      if (get(currentDocId) !== docId) return;
      if (get(editorDraftOrigin) !== origin || get(editorContent) !== text) {
        pushToast('Reload skipped: you kept editing, so your text was not discarded.', 8000);
        return;
      }
      clearDraft(openDocDraftKey());
      window.dispatchEvent(new CustomEvent('verso:reload-doc', {
        detail: { content: fresh.content, head: fresh.head, generation },
      }));
      // The editor is clean now, so Save is disabled: focus lands in it.
      await tick();
      focusAfterConflict();
    } catch (err) {
      // Retry would save, not reload; offer only Dismiss.
      saveError = {
        message: err instanceof Error ? err.message : String(err),
        retry: false,
        retryOnReconnect: false,
        commitMessage: '',
      };
    }
  }

  /** Conflict choice: keep editing; nothing is saved or discarded. */
  function dismissDiskConflict() {
    diskConflict = null;
    focusAfterConflict();
  }

  function handleDiskConflictKeydown(e: KeyboardEvent) {
    if (e.key !== 'Escape' || e.isComposing) return;
    e.preventDefault();
    dismissDiskConflict();
  }

  function handleIdentitySaved() {
    // A blur save that stopped to ask who the user is finishes as one,
    // without the message prompt; an explicit save goes on to the message.
    if (pendingAutoSave) {
      pendingAutoSave = false;
      doSave('');
      return;
    }
    savePrompt = 'message';
  }
</script>

<header class="topbar">
  <!-- Outside .topbar-left, which gives way to the controls on narrow screens. -->
  <div class="topbar-nav">
    {#if isVsoPub}
      <!-- The only Home link on vso.pub; the landing page is linked from /home,
           the help popover and the end of each document. -->
      <a
        class="verso-mark home-mark"
        class:active={onHomePage}
        href="/home"
        title="Home"
        aria-label="Home"
        aria-current={onHomePage ? 'page' : undefined}
      >
        <svg viewBox="58 10 154 163" fill="currentColor" aria-hidden="true"><path d="M79 29.7L81.7 84.8 83.6 106.1 85.7 121.8 88.5 135.5 91.9 145.9 95.4 151.6 97.6 153.4 99.6 153.9 103.3 153.1 107.6 151.1 112.4 147.6 117.6 142.8 121.9 137.7 126.3 131.7 135.9 115.5 144.5 97.6 151.8 78.8 159.3 55 165.1 31 166.6 27.8 169.3 25.5 171.2 25 173.1 25.1 175.7 26 179 28.8 186.1 36.9 189.2 39.1 194.1 38.4 198.7 36.9 203.8 34.4 207.6 31.6C207.8 31.3 208.7 32.2 208.4 32.4L208 32.9 199.1 43.9 194.3 47.4 189.1 49 185.4 48.4 180.9 45.7 170.7 34.7 173.5 34.6 174.9 33 170.3 52.4 165.2 70.2 159.6 86.6 154.5 99.5 148.3 113.1 142.9 123.6 137.3 133 130.9 142.5 122.9 152.8 117 159.3 112 163.9 106.8 167.5 101.1 169.8 96 170.4 91.9 169.9 88 168.4 84.6 166.1 80.9 162.4 77.9 158.1 75.4 153.1 71 139.9 67.7 123 64.7 97.6 62.8 71.1 61 30.3Q64.5 24.1 70.3 20.2 76.1 13 82 14.3 82.2 19.8 80.9 25.2 79.8 27.8 79 29.7Z"/></svg>
      </a>
    {:else}
      <span class="verso-mark" aria-hidden="true">
        <svg viewBox="58 10 154 163" fill="currentColor" aria-hidden="true"><path d="M79 29.7L81.7 84.8 83.6 106.1 85.7 121.8 88.5 135.5 91.9 145.9 95.4 151.6 97.6 153.4 99.6 153.9 103.3 153.1 107.6 151.1 112.4 147.6 117.6 142.8 121.9 137.7 126.3 131.7 135.9 115.5 144.5 97.6 151.8 78.8 159.3 55 165.1 31 166.6 27.8 169.3 25.5 171.2 25 173.1 25.1 175.7 26 179 28.8 186.1 36.9 189.2 39.1 194.1 38.4 198.7 36.9 203.8 34.4 207.6 31.6C207.8 31.3 208.7 32.2 208.4 32.4L208 32.9 199.1 43.9 194.3 47.4 189.1 49 185.4 48.4 180.9 45.7 170.7 34.7 173.5 34.6 174.9 33 170.3 52.4 165.2 70.2 159.6 86.6 154.5 99.5 148.3 113.1 142.9 123.6 137.3 133 130.9 142.5 122.9 152.8 117 159.3 112 163.9 106.8 167.5 101.1 169.8 96 170.4 91.9 169.9 88 168.4 84.6 166.1 80.9 162.4 77.9 158.1 75.4 153.1 71 139.9 67.7 123 64.7 97.6 62.8 71.1 61 30.3Q64.5 24.1 70.3 20.2 76.1 13 82 14.3 82.2 19.8 80.9 25.2 79.8 27.8 79 29.7Z"/></svg>
      </span>
    {/if}
    {#if home}
      <a
        class="topbar-btn home-btn"
        class:active={onHomePage}
        href="/home"
        title={home.title}
        aria-label={home.title}
        aria-current={onHomePage ? 'page' : undefined}
      >
        <svg class="btn-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
          <path d="M2 8 L8 2 L14 8"/>
          <path d="M4 8 L4 14 L12 14 L12 8"/>
        </svg>
        <span class="btn-label">{home.label}</span>
      </a>
    {/if}
  </div>
  {#if showLeft}
    <div class="topbar-left">
      {#if $doc}
        <span class="doc-path">
          {#if showTitle}
            <button class="doc-title" use:hideWhenSqueezed={$doc.title} onclick={backToTop} title={$doc.title} aria-label="{$doc.title} (back to top)">{$doc.title}</button>
          {/if}
          {#if showTitle && showFilename}
            <span class="separator">/</span>
          {/if}
          {#if showFilename}
            <span class="doc-filename">{$doc.filename}</span>
          {/if}
        </span>
      {:else}
        <span class="doc-path"><span class="doc-title">verso</span></span>
      {/if}
    </div>
  {/if}
  <!-- Separate from .topbar-left so a long title can shrink to nothing
       without taking the indicators with it. -->
  <div class="topbar-status">
    <!-- Nothing to say while connected; only a problem gets a label. -->
    {#if $connectionStatus === 'disconnected' || $connectionStatus === 'reconnecting'}
      {@const label = $connectionStatus === 'reconnecting' ? 'reconnecting' : 'offline'}
      <span
        class="connection-status"
        aria-hidden="true"
        class:reconnecting={$connectionStatus === 'reconnecting'}
        title={$connectionStatus === 'reconnecting' ? 'Connection lost, reconnecting…' : 'Can\'t reach the server. Live updates are paused; still retrying.'}
      >
        <span class="status-dot" aria-hidden="true"></span>
        <span class="connection-label">{label}</span>
      </span>
    {/if}
    {#if $editMode && $isDirty}
      <span class="dirty-indicator" title={offline ? 'Unsaved changes. ' + SAVE_OFFLINE_REASON : 'Unsaved changes'} aria-label="unsaved changes">●</span>
      {#if $diskChanged}
        <!-- The screen-reader status below announces it; this is the visual copy. -->
        <span class="disk-notice" aria-hidden="true" title="The file was edited outside verso. Saving merges those changes in, or asks first if they overlap yours."><span class="disk-notice-long">File changed on disk</span><span class="disk-notice-short">On disk</span></span>
      {/if}
    {:else if readingDraft}
      <span class="dirty-indicator" title="Unsaved changes, kept as a draft. Edit to continue or save them." aria-label="unsaved changes kept as a draft">●</span>
    {/if}
    {#if savingTicks}
      <!-- Not announced: the checkbox says its own state, and "Saved" follows. -->
      <span class="saved-notice" aria-hidden="true">Saving…</span>
    {:else if savedNotice}
      {@const [savedLead, ...savedRest] = savedNotice.split(' · ')}
      {@const savedDetail = savedRest.join(' · ')}
      <!-- The screen-reader status below announces it; this is the visual copy. -->
      <span class="saved-notice" aria-hidden="true">{savedLead}<span class="saved-detail">{' · ' + savedDetail}</span></span>
    {/if}
    {#if $syncStatus && $syncStatus.enabled && ($syncStatus.state === 'synced' || $syncStatus.state === 'ahead' || $syncStatus.state === 'behind' || $syncStatus.state === 'conflict' || $syncStatus.state === 'error')}
      {@const s = $syncStatus.state}
      <!--
        `behind` intentionally gets both `.synced` (base color) and `.syncing`
        (spin animation). The later rule overrides color; this overlap is
        deliberate — don't "clean it up" by dropping one.
        `behind` with an error is waiting for a commit, not under way, so it
        doesn't spin.
      -->
      <span
        class="sync-indicator"
        class:synced={s === 'synced' || s === 'ahead' || s === 'behind'}
        class:syncing={s === 'behind'}
        class:held={s === 'behind' && $syncStatus.error}
        class:fully-synced={s === 'synced'}
        class:conflict={s === 'conflict'}
        class:error={s === 'error'}
        title={'sync: ' + s + ($syncStatus.error ? ' — ' + $syncStatus.error : '')}
        aria-label={'sync ' + s + ($syncStatus.error ? ': ' + $syncStatus.error : '')}
      >
        {#if s === 'conflict'}
          ✕
        {:else if s === 'error'}
          !
        {:else if s === 'behind'}
          ↻
        {:else}
          ✓
        {/if}
      </span>
    {/if}
  </div>
  {#if $taskSave.needsIdentity}
    <div class="task-identity" role="dialog" aria-label="Who ticked these items?" tabindex="-1" onfocusin={noteTaskIdentityFocus}>
      <IdentityForm
        onSave={() => closeTaskIdentity(false)}
        onCancel={() => closeTaskIdentity(true)}
        submitLabel="Save"
        cancelLabel="Stay anonymous"
        autofocus={false}
      />
    </div>
  {/if}
  <!-- Always mounted so a dropped connection is announced. Outside
       .topbar-status so that container can still hide when empty. -->
  <span class="sr-only" role="status">{$connectionStatus === 'reconnecting' ? 'Connection lost, reconnecting' : $connectionStatus === 'disconnected' ? 'Offline' : ''}</span>
  <span class="sr-only" role="status">{$taskSave.needsIdentity ? 'Enter your name to save the items you ticked' : savedNotice ?? ''}</span>
  <span class="sr-only" role="status">{$editMode && $isDirty && $diskChanged ? 'File changed on disk' : ''}</span>
  <div class="topbar-spacer"></div>
  <div class="topbar-right">
    {#if $doc}
      <!--
        Every button exists in every mode, in the same order, so switching
        modes never moves a click target. Buttons that don't apply are
        disabled with a title saying why. Labels that change are stacked in
        one grid cell so the button is always as wide as its longest label.
      -->
      <div class="btn-group" role="group" aria-label="Panels">
        <button
          class="topbar-btn"
          class:active={$outlinePaneOpen && $viewMode === 'doc' && !$editMode}
          aria-pressed={$outlinePaneOpen && $viewMode === 'doc' && !$editMode}
          aria-label="Outline"
          disabled={$viewMode !== 'doc' || $editMode}
          data-panel-toggle="outline"
          onclick={() => togglePanel('outline', outlinePaneOpen)}
          title={$viewMode !== 'doc' ? 'Outline is unavailable while comparing revisions' : $editMode ? 'Outline is unavailable in edit mode' : 'Outline'}
        >
          <svg class="btn-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
            <line x1="2" y1="4" x2="14" y2="4"/>
            <line x1="5" y1="8" x2="14" y2="8"/>
            <line x1="5" y1="12" x2="14" y2="12"/>
            <line x1="2" y1="8" x2="3.5" y2="8"/>
            <line x1="2" y1="12" x2="3.5" y2="12"/>
          </svg>
          <span class="btn-label">outline</span>
        </button>
        {#if controls.history}
        <button
          class="topbar-btn"
          class:active={$sidebarOpen}
          aria-pressed={$sidebarOpen}
          data-panel-toggle="history"
          onclick={() => togglePanel('history', sidebarOpen)}
          aria-label="History"
          title="History"
        >
          <svg class="btn-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
            <circle cx="8" cy="8" r="6"/>
            <polyline points="8,5 8,8 10.5,9.5"/>
          </svg>
          <span class="btn-label">history</span>
        </button>
        {/if}
        {#if controls.review}
        <button
          class="topbar-btn"
          class:active={$reviewPanelOpen}
          aria-pressed={$reviewPanelOpen}
          data-panel-toggle="review"
          onclick={() => togglePanel('review', reviewPanelOpen)}
          aria-label="Review"
          title="Review"
        >
          <svg class="btn-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
            <path d="M2 3 h12 v8 h-4.5 l-1.5 2 l-1.5 -2 h-4.5 z"/>
          </svg>
          <span class="btn-label">review</span>
        </button>
        {/if}
      </div>
      <span class="group-divider" aria-hidden="true"></span>
      <div class="btn-group" role="group" aria-label="Actions">
        {#if controls.edit}
        <button
          bind:this={editToggle}
          data-mode-toggle
          class="topbar-btn edit-toggle"
          class:active={$editMode}
          class:blocked={editBlocked && $viewMode === 'doc'}
          aria-label={$editMode ? 'Read' : 'Edit'}
          aria-pressed={$editMode}
          aria-disabled={editBlocked}
          aria-describedby={editBlocked ? 'edit-blocked-reason' : undefined}
          disabled={$viewMode !== 'doc'}
          onclick={toggleEdit}
          title={$viewMode !== 'doc' ? 'Editing is unavailable while comparing revisions' : $editMode ? 'Back to reading mode' : editBlockReason ?? 'Edit source'}
        >
          {#if $editMode}
            <!-- open book -->
            <svg class="btn-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
              <path d="M8 4.5 C6.5 3.2 4.3 3 2 3.5 L2 13 C4.3 12.5 6.5 12.7 8 14 C9.5 12.7 11.7 12.5 14 13 L14 3.5 C11.7 3 9.5 3.2 8 4.5 Z"/>
              <line x1="8" y1="4.5" x2="8" y2="14"/>
            </svg>
          {:else}
            <svg class="btn-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
              <path d="M11 2.5 L13.5 5 L6 12.5 L3 13 L3.5 10 Z"/>
              <line x1="9.5" y1="4" x2="12" y2="6.5"/>
            </svg>
          {/if}
          <span class="btn-label label-stack" aria-hidden="true">
            <span class:hidden={$editMode}>edit</span>
            <span class:hidden={!$editMode}>read</span>
          </span>
        </button>
        {#if editBlocked}
          <span id="edit-blocked-reason" class="visually-hidden">{editBlockReason}</span>
        {/if}
        {/if}
        {#if controls.save}
        <div class="save-wrapper">
          <button
            bind:this={saveButton}
            class="topbar-btn"
            class:busy={saving}
            class:slot-hidden={!$editMode && !saving}
            aria-label="Save"
            disabled={save.disabled}
            onclick={() => triggerSave()}
            onmousedown={(e) => e.preventDefault()}
            aria-busy={saving}
            title={save.title}
          >
            {#if saving}
              <svg class="btn-icon spin" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
                <circle cx="8" cy="8" r="5" stroke-dasharray="20 12"/>
              </svg>
            {:else}
              <svg class="btn-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
                <path d="M3 3 h7 l3 3 v7 H3 Z"/>
                <rect x="5" y="3" width="4" height="3"/>
                <rect x="4" y="9" width="8" height="4"/>
              </svg>
            {/if}
            <!-- One label: the spinner says it's saving. A "saving…" label
                 would size the slot, which stays reserved (blank) while
                 reading, to its longer text. -->
            <span class="btn-label" aria-hidden="true">save</span>
          </button>
          {#if savePrompt !== null}
            <!-- svelte-ignore a11y_no_static_element_interactions -->
            <!-- svelte-ignore a11y_click_events_have_key_events -->
            <div class="save-backdrop" onclick={closeSavePrompt}></div>
            <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
            <div class="save-popover" role="dialog" aria-label="Save changes" tabindex="-1" onkeydown={handleSavePromptKeydown}>
              {#if savePrompt === 'identity' || !$effectiveIdentity}
                <IdentityForm
                  onSave={handleIdentitySaved}
                  onCancel={() => { if ($effectiveIdentity) savePrompt = 'message'; else closeSavePrompt(); }}
                />
              {:else}
                <label class="commit-label" for="commit-message">Describe your changes (optional)</label>
                <!-- Placeholder matches DEFAULT_COMMIT_MESSAGE in serve.rs and rest.rs. -->
                <input
                  id="commit-message"
                  class="commit-input"
                  placeholder="edit"
                  bind:value={commitMessage}
                  bind:this={commitMessageEl}
                  onkeydown={handleCommitMessageKeydown}
                />
                <div class="commit-identity">
                  <IdentityNote identity={$effectiveIdentity} verb="Saving as" onChange={() => { pendingAutoSave = false; savePrompt = 'identity'; }} />
                </div>
                <div class="commit-actions">
                  <button class="commit-cancel" onclick={closeSavePrompt}>Cancel</button>
                  <button class="commit-submit" onclick={() => doSave(commitMessage)}>Save</button>
                </div>
              {/if}
            </div>
          {:else if diskConflict !== null}
            <!-- svelte-ignore a11y_no_static_element_interactions -->
            <!-- svelte-ignore a11y_click_events_have_key_events -->
            <div class="save-backdrop" onclick={dismissDiskConflict}></div>
            <div
              class="save-popover disk-conflict"
              role="alertdialog"
              aria-labelledby="disk-conflict-title"
              aria-describedby="disk-conflict-body"
              tabindex="-1"
              bind:this={diskConflictEl}
              onkeydown={handleDiskConflictKeydown}
            >
              <p id="disk-conflict-title" class="disk-conflict-title">Not saved: the file changed on disk</p>
              <p id="disk-conflict-body" class="disk-conflict-body">{diskConflict.reason === 'overlap'
                ? 'It was changed outside this editor since you opened it, in the same place you edited. Your edits are kept.'
                : diskConflict.reason === 'whole_document'
                ? 'It was changed outside this editor since you opened it, and too many lines changed to merge automatically. Your edits are kept.'
                : diskConflict.reason === 'changing'
                  ? 'Another program kept writing to it while saving. Your edits are kept.'
                  : 'It was changed outside this editor since you opened it, and a revision was saved meanwhile, so it can’t be merged automatically. Your edits are kept.'}</p>
              <div class="commit-actions">
                <button class="commit-cancel" onclick={reloadFromDisk} title="Discard your unsaved edits and load the file from disk">Reload</button>
                <button class="commit-submit" onclick={overwriteDisk} title="Save your version over the file on disk">Overwrite</button>
              </div>
            </div>
          {:else if saveError !== null}
            <!-- svelte-ignore a11y_no_static_element_interactions -->
            <!-- svelte-ignore a11y_click_events_have_key_events -->
            <div class="save-backdrop" onclick={dismissSaveError}></div>
            <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
            <div class="error-popover save-error" role="alert" onkeydown={handleSaveErrorKeydown}>
              <p class="save-error-message">{saveError.message}</p>
              <div class="commit-actions">
                <button class="commit-cancel" bind:this={dismissButton} onclick={dismissSaveError}>Dismiss</button>
                {#if saveError.retry}
                  {@const retryMessage = saveError.commitMessage}
                  <button class="commit-submit" bind:this={retryButton} onclick={() => retrySave(retryMessage)}>Retry</button>
                {/if}
              </div>
            </div>
          {/if}
        </div>
        {/if}
        {#if !onLanding}
        <div class="share-wrapper">
          <!-- svelte-ignore a11y_no_static_element_interactions -->
          <button
            bind:this={shareButton}
            class="topbar-btn"
            class:busy={pushing}
            class:error={shareError !== null}
            class:active={showQR || notShared}
            aria-label="Share"
            onclick={copyShareLink}
            onkeydown={handleShareKeydown}
            title={shareError ?? (isHosted ? 'Copy link' : 'Push to the remote and copy the link')}
            aria-expanded={showQR || shareError !== null || notShared}
            aria-haspopup="true"
            aria-busy={pushing}
            disabled={pushing}
          >
            {#if pushing}
              <svg class="btn-icon spin" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
                <circle cx="8" cy="8" r="5" stroke-dasharray="20 12"/>
              </svg>
            {:else if linkCopied}
              <svg class="btn-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
                <polyline points="3,8 6.5,11.5 13,5"/>
              </svg>
            {:else if shareError !== null}
              <svg class="btn-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
                <line x1="3" y1="3" x2="13" y2="13"/>
                <line x1="13" y1="3" x2="3" y2="13"/>
              </svg>
            {:else}
              <svg class="btn-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
                <path d="M6.5 9.5a3.5 3.5 0 0 0 5 0l2-2a3.5 3.5 0 0 0-5-5L7.5 3.5"/>
                <path d="M9.5 6.5a3.5 3.5 0 0 0-5 0l-2 2a3.5 3.5 0 0 0 5 5l1-1"/>
              </svg>
            {/if}
            <span class="btn-label label-stack">
              <span class:hidden={pushing || linkCopied || shareError !== null}>share</span>
              <span class:hidden={!pushing}>{isHosted ? 'sharing…' : 'pushing…'}</span>
              <span class:hidden={pushing || !linkCopied}>copied!</span>
              <span class:hidden={pushing || linkCopied || shareError === null}>failed</span>
            </span>
          </button>
          <span class="sr-only" role="status">{shareStatus}</span>
          {#if shareError !== null}
            <!-- svelte-ignore a11y_no_static_element_interactions -->
            <!-- svelte-ignore a11y_click_events_have_key_events -->
            <div class="qr-backdrop" onclick={() => { shareError = null; }}></div>
            <div class="error-popover" role="alert">
              <p class="error-message">{shareError}</p>
            </div>
          {:else if notShared}
            <!-- svelte-ignore a11y_no_static_element_interactions -->
            <!-- svelte-ignore a11y_click_events_have_key_events -->
            <div class="qr-backdrop" onclick={closeNotShared}></div>
            <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
            <div
              bind:this={shareInfoPopover}
              class="share-info-popover"
              role="dialog"
              aria-labelledby="share-info-title"
              tabindex="-1"
              onkeydown={(e) => { if (e.key === 'Escape') closeNotShared(); }}
            >
              <p id="share-info-title" class="share-info-title">Not shared yet</p>
              <p class="share-info-body">
                This document has no remote. To publish it and get a share link, run:
              </p>
              <div class="share-info-cmd">
                <code>{shareCommand}</code>
                <button class="share-info-copy" onclick={copyShareCommand} title="Copy command">
                  <span aria-live="polite">{shareCmdCopy === 'copied' ? 'copied!' : shareCmdCopy === 'failed' ? 'select to copy' : 'copy'}</span>
                </button>
              </div>
            </div>
          {:else if showQR}
            <!-- svelte-ignore a11y_no_static_element_interactions -->
            <!-- svelte-ignore a11y_click_events_have_key_events -->
            <div class="qr-backdrop" onclick={dismissQR}></div>
            <!-- Interacting with the popover (e.g. selecting the URL) cancels
                 the auto-dismiss for good, so it doesn't vanish mid-copy;
                 the backdrop or Escape closes it. -->
            <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
            <div
              class="qr-popover"
              role="group"
              aria-label="Share link"
              onpointerenter={cancelQRTimeout}
              onfocusin={cancelQRTimeout}
              onkeydown={(e) => { if (e.key === 'Escape') { dismissQR(); shareButton?.focus(); } }}
            >
              <p class="qr-status">{qrStatus}</p>
              <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
              <p class="qr-url" title={qrUrl} tabindex="0" onfocus={selectContents}><span class="qr-url-head">{qrUrlHead}</span><span class="qr-url-tail">{qrUrlTail}</span></p>
              <div bind:this={qrContainer} class="qr-container" role="img" aria-label="QR code for the share link"></div>
            </div>
          {/if}
        </div>
        {/if}
        <HelpButton bind:open={helpOpen} onopen={() => { dismissQR(); shareError = null; savePrompt = null; saveError = null; }} />
      </div>
    {/if}
  </div>
</header>

<style>
  .topbar {
    display: flex;
    align-items: center;
    height: var(--topbar-height);
    padding: 0 16px;
    gap: 12px;
    background: var(--bg);
    border-bottom: var(--border);
    font-family: var(--font-mono);
    font-size: var(--font-size-small);
    flex-shrink: 0;
    position: relative;
    z-index: 100;
  }

  .topbar-nav {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-shrink: 0;
  }

  .topbar-left {
    display: flex;
    align-items: center;
    /* Let the title give way before the controls are pushed off the bar. */
    min-width: 0;
  }

  .topbar-status {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-shrink: 0;
  }

  /* Usually empty now that "connected" shows nothing; don't hold a gap open. */
  .topbar-status:not(:has(*)) {
    display: none;
  }

  .verso-mark {
    display: flex;
    align-items: center;
    flex-shrink: 0;
    color: var(--ink);
  }

  .verso-mark svg {
    width: 18px;
    height: 18px;
  }

  a.verso-mark {
    text-decoration: none;
    transition: color 0.15s;
  }

  @media (prefers-reduced-motion: reduce) {
    a.verso-mark {
      transition: none;
    }
  }

  @media (hover: hover) {
    a.verso-mark:hover {
      color: var(--accent);
    }
  }

  a.verso-mark:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
    border-radius: 2px;
  }

  /* Centered in the hit area the narrow and touch rules below give it. */
  .home-mark {
    justify-content: center;
  }

  /* On /home, the mark shows it is the current page. */
  a.verso-mark.active {
    color: var(--accent);
  }

  /* Title, separator and filename. */
  .doc-path {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
  }

  .doc-title {
    font: inherit;
    font-weight: 600;
    /* Long titles would otherwise push the controls off the bar. */
    max-width: 40vw;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    line-height: 1.2;
    color: var(--ink);
    letter-spacing: -0.01em;
    background: none;
    border: none;
    padding: 0;
  }

  button.doc-title {
    cursor: pointer;
    transition: opacity 0.15s;
    animation: doc-title-in 0.2s ease-out;
  }

  @keyframes doc-title-in {
    from {
      opacity: 0;
    }
  }

  @media (prefers-reduced-motion: reduce) {
    button.doc-title {
      animation: none;
    }
  }

  @media (hover: hover) {
    button.doc-title:hover {
      opacity: 0.7;
    }
  }

  button.doc-title:focus-visible {
    border-radius: 2px;
  }

  /* Cut to a sliver by the controls on a narrow phone (see hideWhenSqueezed):
     a couple of letters and an ellipsis name nothing. The box stays, so
     nothing moves. */
  button.doc-title:global(.squeezed) {
    visibility: hidden;
  }

  .separator {
    color: var(--ink-ghost);
    user-select: none;
  }

  .doc-filename {
    color: var(--ink-faint);
    font-size: var(--font-size-xs);
    max-width: 20vw;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .saved-notice {
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    white-space: nowrap;
    animation: saved-notice-in 0.2s ease-out;
  }

  @keyframes saved-notice-in {
    from {
      opacity: 0;
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .saved-notice {
      animation: none;
    }
  }

  .dirty-indicator {
    font-size: 8px;
    color: var(--accent);
    margin-left: 4px;
    user-select: none;
    line-height: 1;
  }

  .disk-notice-short {
    display: none;
  }

  .disk-notice {
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    white-space: nowrap;
  }

  .connection-status {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    flex-shrink: 0;
    font-size: var(--font-size-xs);
    color: var(--status-disconnected);
    white-space: nowrap;
  }

  .status-dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    /* Empty element, so its min-content width is 0; without this it can be
       squeezed to a sliver. */
    flex-shrink: 0;
    background: var(--status-disconnected);
  }

  .connection-status.reconnecting .status-dot {
    animation: pulse 1.5s infinite;
  }

  @media (prefers-reduced-motion: reduce) {
    .connection-status.reconnecting .status-dot {
      animation: none;
    }
  }

  .sync-indicator {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    min-width: 14px;
    height: 14px;
    margin-left: 6px;
    font-family: var(--font-mono);
    font-size: 11px;
    line-height: 1;
    color: var(--ink-faint);
    user-select: none;
  }

  .sync-indicator.synced {
    color: var(--status-connected);
  }

  .sync-indicator.syncing {
    color: var(--ink-dim);
    animation: spin 1.2s linear infinite;
  }

  .sync-indicator.held {
    animation: none;
  }

  .sync-indicator.conflict,
  .sync-indicator.error {
    color: var(--status-disconnected);
    font-weight: 600;
  }

  @keyframes pulse {
    0%, 100% { opacity: 1; }
    50% { opacity: 0.4; }
  }

  .topbar-spacer {
    flex: 1;
  }

  .topbar-right {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-shrink: 0;
  }

  .btn-group {
    display: flex;
    align-items: center;
    gap: 2px;
  }

  .group-divider {
    width: 1px;
    height: 16px;
    margin: 0 6px;
    background: var(--ink-ghost);
    flex-shrink: 0;
  }

  /*
   * Borderless at rest so the chrome stays quiet. Each state is distinct:
   * hover = neutral fill, active (pressed/open) = accent fill + accent ink,
   * focus-visible = the shared accent ring from app.css.
   *
   * Global (but limited to .topbar) so HelpButton's trigger shares these rules
   * instead of keeping its own copy. Same 0,2,0 specificity as the scoped form.
   */
  :global(.topbar .topbar-btn) {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    line-height: 1;
    min-height: 28px;
    padding: 0 8px;
    border: 1px solid transparent;
    background: transparent;
    color: var(--ink-dim);
    border-radius: 3px;
    cursor: pointer;
    letter-spacing: 0.02em;
    text-decoration: none;
    transition: background-color 0.15s, color 0.15s, border-color 0.15s;
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 5px;
    flex-shrink: 0;
  }

  @media (prefers-reduced-motion: reduce) {
    :global(.topbar .topbar-btn) {
      transition: none;
    }
  }

  @media (hover: hover) {
    :global(.topbar .topbar-btn:where(:not(:disabled)):hover) {
      background: var(--bg-raised);
      color: var(--ink);
    }
  }

  /* Buttons get the shared ring from app.css; the Home link is an <a>, so
     repeat it here with the same offset. */
  :global(.topbar a.topbar-btn:focus-visible) {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }

  :global(.topbar .topbar-btn.active) {
    background: var(--accent-bg);
    color: var(--accent);
    border-color: var(--accent-bg-strong);
  }

  @media (hover: hover) {
    :global(.topbar .topbar-btn.active:hover) {
      background: var(--accent-bg-strong);
      color: var(--accent);
    }
  }

  .btn-icon {
    width: 14px;
    height: 14px;
    flex-shrink: 0;
  }

  .btn-label {
    display: inline;
  }

  /* Alternate labels share one grid cell; the cell is as wide as the widest,
     so swapping labels never resizes the button. */
  /* Must stay above the max-width: 800px block: that block's
     `.btn-label { display: none }` has the same specificity and only wins
     because it comes later, which is what hides these labels on mobile. */
  .label-stack {
    display: inline-grid;
    /* Start-aligned, so the shown label sits beside its icon however much
       longer the hidden ones are. */
    justify-items: start;
  }

  .label-stack > span {
    grid-area: 1 / 1;
  }

  .label-stack > .hidden {
    visibility: hidden;
  }

  .share-wrapper {
    position: relative;
  }

  .sr-only {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }

  .qr-backdrop {
    position: fixed;
    top: var(--topbar-height);
    left: 0;
    right: 0;
    bottom: 0;
    z-index: 9;
  }

  .qr-popover {
    position: absolute;
    top: 100%;
    right: 0;
    z-index: 10;
    background: var(--bg-raised);
    border: var(--border-strong);
    border-radius: 6px;
    box-shadow: 0 4px 24px rgba(0, 0, 0, 0.12);
    margin-top: 6px;
    padding: 12px;
  }

  .qr-status {
    margin: 0 0 4px;
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
  }

  /* One line, truncated in the middle: the head shrinks with an ellipsis,
     the tail keeps its width. user-select: all makes one click select the
     whole URL. */
  .qr-url {
    display: flex;
    width: 180px;
    margin: 0 0 10px;
    font-size: var(--font-size-xs);
    color: var(--ink);
    white-space: nowrap;
    user-select: all;
    cursor: text;
  }

  .qr-url:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
    border-radius: 2px;
  }

  .qr-url-head {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .qr-url-tail {
    flex-shrink: 0;
  }

  /* Ink on paper rather than a black block. Dark mode keeps dark modules
     on a light field (its paper on its ink), since some scanners don't
     read an inverted code. */
  .qr-container {
    width: 144px;
    height: 144px;
    margin: 0 auto;
    color: var(--ink);
    background: var(--bg);
    border: var(--border);
    border-radius: 4px;
  }

  @media (prefers-color-scheme: dark) {
    .qr-container {
      color: var(--bg);
      background: var(--ink);
    }
  }

  .qr-container :global(svg) {
    display: block;
    width: 100%;
    height: 100%;
  }

  :global(.topbar .topbar-btn.error),
  :global(.topbar .topbar-btn.error:hover) {
    color: var(--status-disconnected);
  }

  :global(.topbar .topbar-btn:disabled) {
    cursor: default;
    opacity: 0.7;
  }

  :global(.topbar .topbar-btn:disabled:not(.busy)) {
    opacity: 0.4;
  }

  .visually-hidden {
    position: absolute;
    width: 1px;
    height: 1px;
    margin: -1px;
    padding: 0;
    overflow: hidden;
    clip: rect(0 0 0 0);
    white-space: nowrap;
    border: 0;
  }

  /* aria-disabled rather than disabled so the explanatory tooltip still shows on hover. */
  :global(.topbar .topbar-btn.blocked),
  :global(.topbar .topbar-btn.blocked:hover) {
    cursor: not-allowed;
    opacity: 0.45;
    background: transparent;
    color: var(--ink-dim);
    border-color: transparent;
  }

  .spin {
    animation: spin 0.8s linear infinite;
  }

  @keyframes spin {
    from { transform: rotate(0deg); }
    to { transform: rotate(360deg); }
  }

  .error-popover,
  .share-info-popover {
    position: absolute;
    top: 100%;
    right: 0;
    z-index: 10;
    background: var(--bg-raised);
    border: var(--border-strong);
    border-radius: 6px;
    box-shadow: 0 4px 24px rgba(0, 0, 0, 0.12);
    margin-top: 6px;
    padding: 12px 14px;
    width: max-content;
    max-width: min(320px, calc(100vw - 32px));
  }

  .share-info-popover {
    padding: 14px;
  }

  .error-message {
    margin: 0;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--status-disconnected);
    word-break: break-word;
  }

  .share-info-popover:focus {
    outline: none;
  }

  .share-info-title {
    margin: 0 0 6px;
    font-weight: 600;
    font-size: var(--font-size-small);
    color: var(--ink);
  }

  .share-info-body {
    margin: 0 0 10px;
    font-size: var(--font-size-xs);
    line-height: 1.5;
    color: var(--ink-dim);
  }

  .share-info-cmd {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 6px 6px 6px 10px;
    background: var(--bg-sunken);
    border: var(--border);
    border-radius: 4px;
  }

  .share-info-cmd code {
    min-width: 0;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink);
    overflow-wrap: anywhere;
  }

  .share-info-copy {
    flex-shrink: 0;
  }

  .share-info-copy {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    padding: 2px 8px;
    background: transparent;
    color: var(--ink-dim);
    border: var(--border);
    border-radius: 3px;
    cursor: pointer;
  }

  .share-info-copy:hover {
    color: var(--ink);
  }

  /* Save does nothing in read mode, so it's hidden there. It keeps its
     space so the controls don't shift when switching modes. A save that
     finishes after "read" was clicked stays visible until it's done. */
  .topbar-btn.slot-hidden {
    visibility: hidden;
  }

  .save-wrapper {
    position: relative;
  }

  .save-backdrop {
    position: fixed;
    top: var(--topbar-height);
    left: 0;
    right: 0;
    bottom: 0;
    z-index: 9;
  }

  .save-popover {
    position: absolute;
    top: 100%;
    right: 0;
    z-index: 10;
    background: var(--bg-raised);
    border: var(--border-strong);
    border-radius: 6px;
    box-shadow: 0 4px 24px rgba(0, 0, 0, 0.12);
    margin-top: 6px;
    padding: 14px;
    min-width: 240px;
    width: min(300px, calc(100vw - 24px));
    box-sizing: border-box;
  }

  /* Asked while the reader is ticking, so it leaves the document usable: no backdrop. */
  .task-identity {
    position: absolute;
    top: 100%;
    left: 16px;
    z-index: 10;
    width: min(300px, calc(100vw - 32px));
    margin-top: 6px;
    padding: 14px;
    background: var(--bg-raised);
    border: var(--border-strong);
    border-radius: 6px;
    box-shadow: 0 4px 24px rgba(0, 0, 0, 0.12);
    box-sizing: border-box;
  }

  /* A sentence or two plus actions: sized like the save prompt it
     replaces, wide enough to read as prose rather than a narrow column. */
  .save-wrapper .save-error {
    width: min(300px, calc(100vw - 24px));
    max-width: none;
    padding: 14px;
    box-sizing: border-box;
  }

  .save-error-message {
    margin: 0 0 12px;
    font-size: var(--font-size-small);
    line-height: 1.5;
    color: var(--ink);
    overflow-wrap: anywhere;
  }

  .disk-conflict-title {
    font-size: var(--font-size-small);
    font-weight: 600;
    color: var(--ink);
    margin: 0 0 6px;
  }

  .disk-conflict-body {
    font-size: var(--font-size-small);
    color: var(--ink-dim);
    margin: 0 0 12px;
  }

  .commit-label {
    display: block;
    font-size: var(--font-size-small);
    font-weight: 600;
    color: var(--ink);
    margin-bottom: 8px;
  }

  .commit-input {
    width: 100%;
    border: var(--border-strong);
    border-radius: 4px;
    padding: 7px 10px;
    font-family: var(--font-body);
    font-size: var(--font-size-small);
    color: var(--ink);
    background: var(--bg);
    box-sizing: border-box;
    display: block;
  }

  .commit-input::placeholder {
    color: var(--ink-ghost);
  }

  .commit-input:focus {
    outline: 2px solid var(--accent);
    outline-offset: -1px;
  }

  .commit-identity {
    margin: 8px 0;
  }

  .commit-actions {
    display: flex;
    justify-content: flex-end;
    gap: 6px;
  }

  .commit-cancel {
    padding: 4px 10px;
    border: var(--border);
    border-radius: 4px;
    background: none;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    cursor: pointer;
  }

  .commit-submit {
    padding: 4px 14px;
    border: none;
    border-radius: 4px;
    background: var(--accent);
    color: var(--bg);
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    cursor: pointer;
  }

  @media (hover: hover) {
    .commit-submit:hover:not(:disabled) {
      background: var(--accent-hover);
    }
  }

  @media (pointer: coarse) {
    .commit-cancel,
    .commit-submit {
      min-height: 44px;
      padding: 0 14px;
    }
  }

  /* The label needs ~95px. Below about 900px (with touch padding) the
     controls leave no room for it, so only the dot shows. Screen readers
     get the status from the role="status" span. */
  @media (max-width: 900px) {
    .connection-label {
      display: none;
    }
  }

  /*
   * Icon-only below this. With labels, the controls and the home button need
   * about 710px (775px with touch padding), so labels only show where the
   * whole bar fits with room left for the status indicators.
   */
  @media (max-width: 800px) {
    /* The title alone, in whatever room the controls leave (it ellipsizes).
       The filename would crowd it out, and is in the home list. In reading
       mode the title still shows only once the H1 has scrolled away. */
    .doc-filename,
    .separator,
    .topbar-left:not(:has(button.doc-title)) {
      display: none;
    }

    .doc-title {
      max-width: none;
    }

    .btn-label {
      display: none;
    }

    :global(.topbar .topbar-btn) {
      min-width: 32px;
      min-height: 32px;
      padding: 0 6px;
    }

    .group-divider {
      margin: 0 2px;
    }
  }

  @media (max-width: 600px) {
    /* Green "all good" tells a phone user nothing and costs room the
       controls need at 320px. Unsaved and every other sync state still show.
       Only plain `synced` hides: `ahead` (unpushed commits) and `behind` also
       have .synced, so they need their own class. */
    .sync-indicator.fully-synced {
      display: none;
    }

    /* "Saved" alone; the revision ID doesn't fit beside the controls. */
    .saved-detail {
      display: none;
    }

    /* The full notice would push the controls off a 390px screen. */
    .disk-notice-long {
      display: none;
    }

    .disk-notice-short {
      display: inline;
    }

    /* With nothing left to show, drop the container so it doesn't hold a
       .topbar gap open. */
    .topbar-status:not(:has(> :not(.sync-indicator.fully-synced))) {
      display: none;
    }

    /* Save sits left of center on mobile, so a popover anchored to its right
       edge would run off the left of the screen. Pin it to the viewport. */
    .save-popover,
    .save-wrapper .error-popover {
      position: fixed;
      top: var(--topbar-height);
      left: 16px;
      right: 16px;
      /* Size from left/right, not the base rule's max-content, so a long
         message wraps instead of running off the screen. */
      width: auto;
      min-width: 0;
      max-width: none;
    }
  }

  /*
   * Keep every control, including home and help, on screen down to 320px.
   * Eight 32px buttons plus home leave no room for the decorative mark, and
   * the 32px hit areas are wide enough that the buttons need no gaps.
   * On vso.pub the mark is Home: it stays, in the Home button's place and
   * with the same hit area.
   * With every status indicator showing, the full-size bar needs 407px.
   */
  @media (max-width: 420px) {
    .topbar {
      padding: 0 8px;
      gap: 4px;
    }

    .verso-mark:not(.home-mark) {
      display: none;
    }

    .home-mark {
      min-width: 32px;
      min-height: 32px;
    }

    .topbar-right,
    .btn-group {
      gap: 0;
    }

    /* With the dot, unsaved and sync indicators all showing, 320px is
       otherwise 9px short. */
    .topbar-status {
      gap: 4px;
    }

    .dirty-indicator,
    .sync-indicator {
      margin-left: 0;
    }
  }

  @media (pointer: coarse) {
    :global(.topbar .topbar-btn) {
      min-height: 44px;
    }

    .home-mark {
      min-width: 44px;
      min-height: 44px;
    }
  }

  /* Narrow touch screens: as wide as the Home button it replaces, so the bar
     still fits at 320px. */
  @media (pointer: coarse) and (max-width: 420px) {
    .home-mark {
      min-width: 32px;
    }
  }

  /* Wider padding for touch only where labels show; icon-only stays 32px wide. */
  @media (pointer: coarse) and (min-width: 801px) {
    :global(.topbar .topbar-btn) {
      padding: 0 10px;
    }
  }
</style>
