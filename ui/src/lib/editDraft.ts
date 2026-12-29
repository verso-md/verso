/**
 * Unsaved source-editor text, kept in localStorage so it survives leaving
 * edit mode, a reconnect, and a reload. Saving needs the server, so text
 * typed while offline would otherwise live only in the CodeMirror instance
 * and vanish when it unmounts.
 *
 * A draft records the revision it was edited from; saving sends that as
 * `base_rev`, so the server merges it with anything committed since.
 *
 * Each tab writes its own slot (`tabDraftKey`), so two tabs editing the same
 * document offline can't overwrite each other's text. A tab that opens the
 * editor with no draft of its own opens another tab's (newest first) as a
 * copy: the source slot stays until a save commits the copied text, since
 * the tab that wrote it may still be open. Any others wait and open after
 * the next save, which merges them in.
 */

import { writable } from 'svelte/store';
import type { WorkspaceDoc } from './types';
import { parseUnconfirmedSave, type UnconfirmedSave } from './unconfirmedSave';

/**
 * Bumped on every draft write or clear. localStorage isn't reactive; read
 * this in a `$derived` that checks for a draft so it re-runs when one
 * appears or goes away.
 */
export const draftVersion = writable(0);

export interface EditDraft {
  content: string;
  /** Revision the text was edited from (null: the document had none). */
  baseRev: string | null;
  /**
   * The text the edits were made against, sent as `base_content` on save.
   * Can differ from `baseRev`'s content: after a save that merged changes
   * made on disk, `baseRev` is that merge while the text still lacks them.
   * Absent in drafts written before it was kept.
   */
  baseContent?: string;
  /** Milliseconds since the epoch, when the draft was last written. */
  savedAt: number;
  /** The editor session that wrote it (see `editorDraftOrigin`). */
  origin?: string;
  /**
   * Set when this draft started as a copy of another slot's: that slot and
   * the text copied from it, released once a save commits the copy.
   */
  adoptedFrom?: AdoptedFrom;
  /** A save made from `baseRev` that the server hasn't answered. */
  unconfirmedSave?: UnconfirmedSave;
}

export interface AdoptedFrom {
  key: string;
  content: string;
}

function parseAdoptedFrom(v: unknown): AdoptedFrom | undefined {
  if (!v || typeof v !== 'object') return undefined;
  const a = v as Partial<AdoptedFrom>;
  return typeof a.key === 'string' && typeof a.content === 'string' ? { key: a.key, content: a.content } : undefined;
}

/**
 * Drafts the browser refused to store (storage full or unavailable). They
 * live here instead, so leaving edit mode or opening a comparison doesn't
 * lose them, and a reload warns first (see the beforeunload listener below).
 */
const unpersisted = new Map<string, EditDraft>();

const PREFIX = 'verso-draft:';

if (typeof window !== 'undefined') {
  window.addEventListener('beforeunload', e => {
    if (unpersisted.size === 0) return;
    e.preventDefault();
    e.returnValue = '';
  });
  // Another tab wrote or cleared a draft: re-check the reading-mode dot.
  window.addEventListener('storage', e => {
    if (e.key === null || e.key.startsWith(PREFIX)) draftVersion.update(n => n + 1);
  });
}

/**
 * Identifies this page load. Not kept across reloads (sessionStorage would
 * be copied into a duplicated tab, giving two live tabs one slot): after a
 * reload the old slot is just another tab's draft, which gets taken over.
 */
const TAB_ID = Math.random().toString(36).slice(2) + Date.now().toString(36);

/**
 * Storage key for one document's draft. `api` is the hosted API prefix
 * (`window.__VERSO_API__`), `docPath` the workspace path (null: the default
 * document, see `draftDocPath`), `filename` the document's file name, so two documents served
 * from the same origin at different times don't share a draft.
 */
export function draftKey(api: string | null | undefined, docPath: string | null, filename: string): string {
  return PREFIX + JSON.stringify([api ?? '', docPath ?? '', filename]);
}

/** The fields of a served document that its draft keys are made from. */
type DraftDoc = Pick<WorkspaceDoc, 'local_id' | 'path' | 'default'>;

function findDoc(docId: string | null, workspaceDocs: readonly DraftDoc[]): DraftDoc | undefined {
  return workspaceDocs.find(d => (docId === null ? d.default : d.local_id === docId));
}

/**
 * The workspace path to key a draft by: the default document has one too,
 * so the same draft shows at `/` and at its `/d/<local_id>` URL. `openPath`
 * (the open document's own `path`) answers until the workspace list has
 * loaded, and on a single-document server, whose list is empty. A hosted
 * document has neither.
 */
export function draftDocPath(docId: string | null, workspaceDocs: readonly DraftDoc[], openPath?: string): string | null {
  return findDoc(docId, workspaceDocs)?.path ?? openPath ?? docId;
}

/**
 * Every key a draft of this document may be under, the canonical one
 * (`draftDocPath`) first. Older versions left the path out for drafts written
 * at `/` before the workspace list loaded, or on a single-document server.
 */
export function draftDocKeys(
  api: string | null | undefined,
  docId: string | null,
  workspaceDocs: readonly DraftDoc[],
  filename: string,
  openPath?: string,
): string[] {
  const doc = findDoc(docId, workspaceDocs);
  const paths = [draftDocPath(docId, workspaceDocs, openPath)];
  if (docId === null || doc?.default) paths.push(null);
  return [...new Set(paths.map(p => draftKey(api, p, filename)))];
}

/**
 * A save committed text copied from another slot: drop that slot, unless
 * its tab has written to it since (then it holds newer text, and stays).
 */
export function releaseAdopted(adoptedFrom: AdoptedFrom | undefined): void {
  if (!adoptedFrom) return;
  if (loadDraft(adoptedFrom.key)?.content === adoptedFrom.content) clearDraft(adoptedFrom.key);
}

/** This tab's draft slot for the document under `docKey` (from `draftKey`). */
export function tabDraftKey(docKey: string, tabId = TAB_ID): string {
  return `${docKey}#${tabId}`;
}

/** Every tab's draft of the document under `docKeys` (see draftDocKeys), newest first. */
export function listDrafts(docKeys: string | readonly string[]): { key: string; draft: EditDraft }[] {
  const prefixes = (typeof docKeys === 'string' ? [docKeys] : docKeys).map(k => `${k}#`);
  const matches = (k: string) => prefixes.some(p => k.startsWith(p));
  const keys = new Set([...unpersisted.keys()].filter(matches));
  try {
    const s = storage();
    if (s) {
      for (let i = 0; i < s.length; i++) {
        const k = s.key(i);
        if (k !== null && matches(k)) keys.add(k);
      }
    }
  } catch {
    // Storage unreadable: only drafts held in memory are listed.
  }
  const out: { key: string; draft: EditDraft }[] = [];
  for (const key of keys) {
    const draft = loadDraft(key);
    if (draft) out.push({ key, draft });
  }
  return out.sort((a, b) => b.draft.savedAt - a.draft.savedAt);
}

export interface DraftPick {
  /** The draft to open, or null to start from HEAD. */
  draft: EditDraft | null;
  /** Slot it came from, when it is another tab's (to take over). */
  adoptFrom: string | null;
  /** How many other drafts of this document are still waiting. */
  waiting: number;
  /** Slots whose text already matches HEAD: nothing unsaved, safe to drop. */
  stale: string[];
}

/**
 * Which draft the editor opens with: this tab's own if it has one, else the
 * newest from another tab. The rest wait for a later edit.
 */
export function pickDraft(
  drafts: readonly { key: string; draft: EditDraft }[],
  ownKey: string,
  head: string | null,
  headContent: string,
): DraftPick {
  const stale = drafts.filter(d => d.draft.content === headContent && !d.draft.unconfirmedSave).map(d => d.key);
  const usable = drafts.filter(d => restorableDraft(d.draft, head, headContent) !== null);
  const chosen = usable.find(d => d.key === ownKey) ?? usable[0] ?? null;
  // The slot the chosen draft was copied from isn't another draft waiting:
  // its text is already in the chosen one.
  const copiedFrom = chosen?.draft.adoptedFrom;
  const waiting = usable.filter(d =>
    d !== chosen && !(copiedFrom && d.key === copiedFrom.key && d.draft.content === copiedFrom.content));
  return {
    draft: chosen?.draft ?? null,
    adoptFrom: chosen && chosen.key !== ownKey ? chosen.key : null,
    waiting: chosen ? waiting.length : 0,
    stale,
  };
}

/** The toast shown when the editor opens with a restored draft. */
export function restoredNotice(draft: EditDraft, head: string | null, waiting: number): string {
  let msg = 'Restored your unsaved edits.';
  if (draft.baseRev !== head) {
    msg += ' They were made on an older revision; saving merges them with the changes since.';
  }
  if (waiting > 0) {
    msg += waiting === 1
      ? ' Another tab left a draft of this document too; it opens after you save.'
      : ` Other tabs left ${waiting} more drafts of this document; they open one at a time after you save.`;
  }
  return msg;
}

function storage(): Storage | null {
  try {
    return typeof localStorage === 'undefined' ? null : localStorage;
  } catch {
    return null;
  }
}

export function loadDraft(key: string): EditDraft | null {
  const held = unpersisted.get(key);
  if (held) return held;
  try {
    const raw = storage()?.getItem(key);
    if (!raw) return null;
    const d = JSON.parse(raw) as Partial<EditDraft>;
    const unconfirmedSave = parseUnconfirmedSave(d.unconfirmedSave);
    if (typeof d.content !== 'string') return null;
    if (d.baseRev !== null && typeof d.baseRev !== 'string') return null;
    return {
      content: d.content,
      baseRev: d.baseRev,
      savedAt: typeof d.savedAt === 'number' ? d.savedAt : 0,
      ...(typeof d.baseContent === 'string' ? { baseContent: d.baseContent } : {}),
      ...(typeof d.origin === 'string' ? { origin: d.origin } : {}),
      ...(parseAdoptedFrom(d.adoptedFrom) ? { adoptedFrom: parseAdoptedFrom(d.adoptedFrom) } : {}),
      ...(unconfirmedSave ? { unconfirmedSave } : {}),
    };
  } catch {
    return null;
  }
}

/**
 * Write a draft. Returns false when storage is unavailable or full; the
 * draft is then held in memory for this page instead, and a reload warns.
 */
export function saveDraft(
  key: string,
  content: string,
  baseRev: string | null,
  now = Date.now(),
  origin?: string,
  adoptedFrom?: AdoptedFrom,
  baseContent?: string | null,
  unconfirmedSave?: UnconfirmedSave | null,
): boolean {
  const draft: EditDraft = {
    content, baseRev, savedAt: now,
    ...(typeof baseContent === 'string' ? { baseContent } : {}),
    ...(origin !== undefined ? { origin } : {}),
    ...(adoptedFrom !== undefined ? { adoptedFrom } : {}),
    ...(unconfirmedSave ? { unconfirmedSave } : {}),
  };
  const store = (d: EditDraft) => {
    try {
      const s = storage();
      s?.setItem(key, JSON.stringify(d));
      return !!s;
    } catch {
      return false;
    }
  };
  const stored = store(draft);
  // The save holds the document up to twice more. If that doesn't fit, a reload gets at
  // least the text. The whole draft is still held in memory, and a reload warns.
  if (!stored && unconfirmedSave) store({ ...draft, unconfirmedSave: undefined });
  if (stored) unpersisted.delete(key);
  else unpersisted.set(key, draft);
  draftVersion.update(n => n + 1);
  return stored;
}

/** How long typing pauses before the draft is written. */
export const DRAFT_WRITE_DELAY_MS = 300;

export const DRAFT_KEPT_MESSAGE = 'Unsaved edits kept. They come back when you edit again.';
export const DRAFT_UNSTORED_MESSAGE = "Unsaved edits kept for now, but this browser can't store them: save before reloading.";

/**
 * What to tell the user as the editor closes with unsaved text. Nothing
 * while a save of exactly this text is in flight: the save's own outcome
 * (saved notice, or the kept notice if it fails) follows a moment later.
 */
export function leaveEditNotice(opts: { stored: boolean; current: string; savingContent: string | null }): string | null {
  if (opts.savingContent === opts.current) return null;
  return opts.stored ? DRAFT_KEPT_MESSAGE : DRAFT_UNSTORED_MESSAGE;
}

/** Whether the draft under `key` is in storage, not only held in memory. */
export function draftPersisted(key: string): boolean {
  return !unpersisted.has(key);
}

export function clearDraft(key: string): void {
  let changed = unpersisted.delete(key);
  try {
    const s = storage();
    if (s && s.getItem(key) !== null) {
      s.removeItem(key);
      changed = true;
    }
  } catch {
    // Nothing to do: the stored draft stays until the next write or clear.
  }
  if (changed) draftVersion.update(n => n + 1);
}

/**
 * The draft to restore into the editor for this document, or null when
 * there is none or nothing in it is unsaved (its text already matches HEAD).
 *
 * A base revision missing from the loaded history still restores: the list
 * may be mid-refresh, and dropping the draft would lose the text. If it
 * really belongs to another document, the server rejects the save's unknown
 * `base_rev` rather than committing it here. The one exception is a draft
 * written before the document had any revision: saving without a base
 * would overwrite HEAD, so it applies only while there is still no HEAD.
 */
export function restorableDraft(
  draft: EditDraft | null,
  head: string | null,
  headContent: string,
): EditDraft | null {
  if (!draft) return null;
  // With an unanswered save, HEAD may be about to turn out to be that one's text.
  if (draft.content === headContent && !draft.unconfirmedSave) return null;
  if (draft.baseRev === null && head !== null) return null;
  return draft;
}
