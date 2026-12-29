<script lang="ts">
  import { get } from 'svelte/store';
  import { EditorView, minimalSetup } from 'codemirror';
  import { markdown } from '@codemirror/lang-markdown';
  import { syntaxHighlighting } from '@codemirror/language';
  import { doc, isDirty, editorContent, editorBaseRev, editorBaseContent, editorUnconfirmedSave, markDiskChanged, currentDocId, workspaceDocs, pushToast, savingContent, editorDraftOrigin, editorDraftKey, takeModeSwitchAnchor } from '../lib/stores';
  import { restoreEditAnchor } from '../lib/modeSwitchAnchor';
  import { hangingIndent } from '../lib/hangingIndent';
  import { editorHighlightStyle } from '../lib/editorHighlight';
  import { blurShouldAutosave } from '../lib/docControls';
  import { draftKey, draftDocKeys, draftDocPath, tabDraftKey, listDrafts, pickDraft, releaseAdopted, restoredNotice, saveDraft, clearDraft, leaveEditNotice, DRAFT_WRITE_DELAY_MS } from '../lib/editDraft';

  let editorEl: HTMLDivElement | null = $state(null);

  const theme = EditorView.theme({
    '&': {
      background: 'var(--bg)',
      color: 'var(--ink)',
      height: '100%',
    },
    '&.cm-focused': {
      outline: 'none',
    },
    '.cm-scroller': {
      fontFamily: 'var(--font-mono)',
      fontSize: 'var(--font-size-small)',
      lineHeight: '1.7',
      overflowY: 'auto',
    },
    '.cm-content': {
      maxWidth: 'var(--content-max-width)',
      // Same placement as DocumentView's .document-view (see .content-area
      // in App.svelte), so the text stays put when switching to edit mode
      // with a side panel open. Unlike DocumentView there's no glide here:
      // a transform on .cm-content would throw off CodeMirror's cursor and
      // selection layers, which it positions from measured coordinates.
      // Padding is set in the <style> block below, which can follow
      // DocumentView's breakpoints.
      marginLeft: 'var(--column-margin-left, auto)',
      marginRight: 'auto',
      caretColor: 'var(--accent)',
    },
    '.cm-line': {
      // CodeMirror indents lines 6px by default; drop it so text starts
      // exactly where the reading column's does. hangingIndent
      // (lib/hangingIndent.ts) sets padding-left and text-indent inline on
      // list and quote lines, which would override any padding added here.
      padding: '0',
    },
    '.cm-cursor': {
      borderLeftColor: 'var(--accent)',
    },
    '.cm-selectionBackground': {
      background: 'var(--selection-bg) !important',
    },
    '&.cm-focused .cm-selectionBackground': {
      background: 'var(--selection-bg) !important',
    },
    '.cm-activeLine': {
      backgroundColor: 'var(--bg-raised)',
    },
    '.cm-gutters': {
      display: 'none',
    },
  });

  $effect(() => {
    if (!editorEl) return;

    const d = get(doc);
    const headText = d?.content ?? '';
    const head = d?.head ?? null;
    // Unsaved text from an earlier edit of this document (left edit mode,
    // reloaded, or went offline) lives in a draft until it is saved. This
    // tab writes only its own slot; see editDraft.ts for how tabs share.
    const docKey = draftKey(window.__VERSO_API__, draftDocPath(get(currentDocId), get(workspaceDocs), d?.path), d?.filename ?? '');
    const key = tabDraftKey(docKey);
    // Also the default document's other key, in case a draft was written
    // before the workspace list loaded (see draftDocKeys).
    const docKeys = draftDocKeys(window.__VERSO_API__, get(currentDocId), get(workspaceDocs), d?.filename ?? '', d?.path);
    const pick = pickDraft(listDrafts([docKey, ...docKeys]), key, head, headText);
    for (const k of pick.stale) clearDraft(k);
    const draft = pick.draft;
    const initialText = draft?.content ?? headText;
    editorBaseRev.set(draft ? draft.baseRev : head);
    // Mutable ref so the updateListener and blur closures always see the latest committed content.
    const savedRef = { content: headText };
    // What a save says its edit started from; then kept in step with
    // savedRef. A restored draft carries its own. An older draft without one,
    // written against an older revision, didn't start from the text on disk
    // now: send none, so the server merges by revision alone rather than
    // rebasing the draft from the wrong text.
    editorBaseContent.set(
      draft ? (draft.baseContent ?? (draft.baseRev !== head ? null : headText)) : headText,
    );
    editorUnconfirmedSave.set(draft?.unconfirmedSave ?? null);
    // Tags this editor's drafts, so a save finishing after it closes can
    // tell its draft from one written since (see TopBar's doSave).
    // Not crypto.randomUUID: it is missing outside secure contexts (http on a LAN address).
    const origin = Math.random().toString(36).slice(2) + Date.now().toString(36);
    editorDraftOrigin.set(origin);
    editorDraftKey.set(key);
    // Whether the unsaved text is safely in the draft; if storage fails,
    // a reload warns instead.
    let draftStored = true;

    // Typing writes the draft after a short pause rather than serializing
    // the whole document on every keystroke. flushDraft() writes a pending
    // one at once; anything that reads the draft or ends the editor calls it.
    let draftTimer: ReturnType<typeof setTimeout> | null = null;
    // The slot this editor's text was copied from, if it opened another
    // tab's draft; released once a save commits it (see editDraft.ts).
    let adoptedFrom = pick.adoptFrom !== null && draft
      ? { key: pick.adoptFrom, content: draft.content }
      : draft?.adoptedFrom;

    /** Also while a save is unanswered: it may have been made, so even the text from
     *  before it can be a change to what the server has. */
    function unsaved(current: string): boolean {
      return current !== savedRef.content || get(editorUnconfirmedSave) !== null;
    }

    /** Keep the draft in step with the buffer: written while dirty, gone once clean. */
    function syncDraft(current: string) {
      if (draftTimer !== null) { clearTimeout(draftTimer); draftTimer = null; }
      if (!unsaved(current)) {
        clearDraft(key);
        draftStored = true;
      } else {
        draftStored = saveDraft(key, current, get(editorBaseRev), Date.now(), origin, adoptedFrom, get(editorBaseContent), get(editorUnconfirmedSave));
      }
    }

    function scheduleDraft() {
      if (draftTimer !== null) clearTimeout(draftTimer);
      draftTimer = setTimeout(() => {
        draftTimer = null;
        syncDraft(view.state.doc.toString());
      }, DRAFT_WRITE_DELAY_MS);
    }

    function flushDraft() {
      if (draftTimer !== null) syncDraft(view.state.doc.toString());
    }

    editorContent.set(initialText);
    if (draft) {
      // Another tab's draft (or this tab's from before a reload): copy it
      // into this tab's slot. The source stays: its tab may still be open,
      // and deleting its only stored copy would leave a reload there with
      // nothing to restore. It goes once a save commits the copy.
      if (pick.adoptFrom !== null) {
        draftStored = saveDraft(key, draft.content, draft.baseRev, Date.now(), origin, adoptedFrom, draft.baseContent, draft.unconfirmedSave);
      }
      isDirty.set(true);
      pushToast(restoredNotice(draft, head, pick.waiting), pick.waiting > 0 || draft.baseRev !== head ? 10000 : 4000);
    }

    // What the last pointer press landed on. It comes before the blur it
    // causes, so the blur can tell a click on a link (leaving the page)
    // from one elsewhere; see blurShouldAutosave.
    let lastPointerTarget: Element | null = null;
    function onPointerDown(e: PointerEvent) {
      lastPointerTarget = e.target instanceof Element ? e.target : null;
    }
    document.addEventListener('pointerdown', onPointerDown, true);

    const view = new EditorView({
      doc: initialText,
      extensions: [
        minimalSetup,
        markdown(),
        EditorView.lineWrapping,
        hangingIndent,
        theme,
        syntaxHighlighting(editorHighlightStyle),
        EditorView.updateListener.of((update) => {
          if (update.docChanged) {
            const current = update.state.doc.toString();
            editorContent.set(current);
            isDirty.set(unsaved(current));
            scheduleDraft();
          }
        }),
        EditorView.domEventHandlers({
          focus: () => {
            // A press that ended back in the editor wasn't on its way out.
            lastPointerTarget = null;
            return false;
          },
          blur: (event) => {
            if (get(isDirty) && blurShouldAutosave({
              relatedTarget: (event as FocusEvent).relatedTarget as Element | null,
              pointerTarget: lastPointerTarget,
              backdropPresent: !!document.querySelector('.save-backdrop'),
            })) {
              window.dispatchEvent(new CustomEvent('verso:save-request', { detail: { auto: true } }));
            }
            return false;
          },
        }),
      ],
      parent: editorEl,
    });

    view.focus();
    // Coming from the reading view: open where the reader was.
    const anchor = takeModeSwitchAnchor('edit');
    const cancelRestore = anchor ? restoreEditAnchor(view, anchor) : null;

    function onSaved(e: Event) {
      const savedContent = (e as CustomEvent<string>).detail;
      savedRef.content = savedContent;
      editorBaseContent.set(savedContent);
      const current = view.state.doc.toString();
      isDirty.set(unsaved(current));
      releaseAdopted(adoptedFrom);
      adoptedFrom = undefined;
      syncDraft(current);
    }
    window.addEventListener('verso:saved', onSaved);

    // An earlier save turned out to be made (see TopBar's doSave), and newer text is
    // about to be sent. That text is still unsaved, and so is a draft it was copied from.
    function onEarlierSaved(e: Event) {
      const savedContent = (e as CustomEvent<string>).detail;
      savedRef.content = savedContent;
      editorBaseContent.set(savedContent);
      const current = view.state.doc.toString();
      isDirty.set(unsaved(current));
      syncDraft(current);
    }
    window.addEventListener('verso:earlier-saved', onEarlierSaved);

    // A save moves the base revision on; a draft of text typed since must
    // record the new one, or saving it later would merge from too far back.
    const unsubscribeBaseRev = editorBaseRev.subscribe(() => {
      if (get(isDirty)) syncDraft(view.state.doc.toString());
    });
    // In the draft from before a save is sent, in case the page closes before the answer.
    const unsubscribeUnconfirmed = editorUnconfirmedSave.subscribe(() => {
      const current = view.state.doc.toString();
      const was = get(isDirty);
      isDirty.set(unsaved(current));
      if (was || get(isDirty)) syncDraft(current);
    });

    // The draft normally survives a reload. If it couldn't be stored, ask
    // before throwing the text away.
    function onBeforeUnload(e: BeforeUnloadEvent) {
      flushDraft();
      if (!get(isDirty) || draftStored) return;
      e.preventDefault();
      e.returnValue = '';
    }
    window.addEventListener('beforeunload', onBeforeUnload);
    // pagehide also covers mobile tab discards, where beforeunload may not fire.
    window.addEventListener('pagehide', flushDraft);

    function onRemoteContent(e: Event) {
      const newContent = (e as CustomEvent<string>).detail;
      // Update the saved baseline before dispatching so the updateListener
      // (which fires synchronously inside dispatch) sees the correct baseline
      // and does not transiently set isDirty=true.
      savedRef.content = newContent;
      editorBaseContent.set(newContent);
      markDiskChanged(false);
      // Already showing it (e.g. the WS echo of our own save): replacing the
      // whole buffer would only move the cursor.
      if (view.state.doc.toString() === newContent) {
        isDirty.set(false);
        editorUnconfirmedSave.set(null);
        clearDraft(key);
        return;
      }
      view.dispatch({
        changes: { from: 0, to: view.state.doc.length, insert: newContent },
      });
      // This also makes isDirty false: the text matches savedRef.content. What is typed from here on starts from this text, not from an earlier save's.
      editorUnconfirmedSave.set(null);
    }
    window.addEventListener('verso:remote-content', onRemoteContent);

    return () => {
      cancelRestore?.();
      // Leaving edit mode (or the document) keeps unsaved text in the draft,
      // which comes back on the next edit. This is the write that counts;
      // say so, so it isn't a surprise. If storage refuses it, saveDraft
      // holds it in memory, so every exit path (read, compare, another
      // document) keeps it for this page.
      if (draftTimer !== null) { clearTimeout(draftTimer); draftTimer = null; }
      if (get(isDirty)) {
        const current = view.state.doc.toString();
        draftStored = saveDraft(key, current, get(editorBaseRev), Date.now(), origin, adoptedFrom, get(editorBaseContent), get(editorUnconfirmedSave));
        const notice = leaveEditNotice({ stored: draftStored, current, savingContent: get(savingContent) });
        if (notice) pushToast(notice, 8000);
      } else {
        // Clean (e.g. undone back to the saved text before the debounced
        // write ran) or discarded on purpose: an older draft must not come
        // back on the next edit.
        clearDraft(key);
      }
      editorDraftOrigin.set(null);
      editorDraftKey.set(null);
      unsubscribeBaseRev();
      unsubscribeUnconfirmed();
      window.removeEventListener('beforeunload', onBeforeUnload);
      window.removeEventListener('pagehide', flushDraft);
      document.removeEventListener('pointerdown', onPointerDown, true);
      view.destroy();
      isDirty.set(false);
      editorContent.set(null);
      editorBaseRev.set(null);
      editorBaseContent.set(null);
      editorUnconfirmedSave.set(null);
      markDiskChanged(false);
      window.removeEventListener('verso:saved', onSaved);
      window.removeEventListener('verso:earlier-saved', onEarlierSaved);
      window.removeEventListener('verso:remote-content', onRemoteContent);
    };
  });
</script>

<div bind:this={editorEl} class="source-editor"></div>

<style>
  .source-editor {
    height: 100%;
    overflow: hidden;
  }

  :global(.source-editor .cm-editor) {
    height: 100%;
  }

  /* Text starts where it does in reading mode: DocumentView's
     .document-view padding plus the .prose gutter (2rem, dropped at
     <=640px), so switching modes doesn't move the text column. */
  .source-editor :global(.cm-editor .cm-content) {
    padding: 48px 24px 120px calc(24px + 2rem);
  }

  @media (max-width: 640px) {
    .source-editor :global(.cm-editor .cm-content) {
      padding-left: 24px;
    }
  }

  @media (max-width: 600px) {
    .source-editor :global(.cm-editor .cm-content) {
      padding: 24px 16px 80px;
    }
  }
</style>
