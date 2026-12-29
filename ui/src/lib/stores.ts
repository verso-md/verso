import type { UnconfirmedSave } from './unconfirmedSave';
import { derived, get, writable, type Readable, type Writable } from 'svelte/store';
import type { Doc, DocAuthor, Revision, Comment, Contributor, Suggestion, SyncStatus, WorkspaceDoc, OutlineItem } from './types';
import { latestWins } from './latestWins';
import type { RevisionLinkError } from './revisionLink';
import type { ModeSwitchAnchor } from './modeSwitchAnchor';

export interface ToastAction {
  label: string;
  run: () => void;
}

export interface Toast {
  id: number;
  message: string;
  action?: ToastAction;
  /** The message names an agent, so mark it with an icon. */
  agent?: boolean;
}

function localStorageBool(key: string, defaultValue: boolean) {
  let stored: string | null = null;
  if (typeof localStorage !== 'undefined') {
    try {
      stored = localStorage.getItem(key);
    } catch {
      stored = null;
    }
  }
  const initial = stored === null ? defaultValue : stored === 'true';
  const store = writable(initial);
  store.subscribe(v => {
    if (typeof localStorage !== 'undefined') {
      try {
        localStorage.setItem(key, String(v));
      } catch {
        // Ignore storage write failures and keep the in-memory store value.
      }
    }
  });
  return store;
}

export interface ContributorIdentity {
  name: string;
  email: string;
}

function localStorageJson<T>(key: string, defaultValue: T | null): Writable<T | null> {
  let initial: T | null = defaultValue;
  if (typeof localStorage !== 'undefined') {
    try {
      const raw = localStorage.getItem(key);
      if (raw !== null) initial = JSON.parse(raw) as T;
    } catch {
      initial = defaultValue;
    }
  }
  const store = writable<T | null>(initial);
  store.subscribe(v => {
    if (typeof localStorage !== 'undefined') {
      try {
        if (v === null) {
          localStorage.removeItem(key);
        } else {
          localStorage.setItem(key, JSON.stringify(v));
        }
      } catch {
        // Ignore storage write failures.
      }
    }
  });
  return store;
}

export const doc = writable<Doc | null>(null);
export const loadError = writable<'network' | 'not-found' | 'signed-out' | 'unreadable' | RevisionLinkError | null>(null);
export const revisions = writable<Revision[]>([]);
export const comments = writable<Comment[]>([]);
export const suggestions = writable<Suggestion[]>([]);
export const contributors = writable<Contributor[]>([]);
/** Every loader of `contributors` writes through this, so a slow older fetch
 *  can't drop an agent that a newer one just added. */
export const contributorsOrder = latestWins();
export const viewMode = writable<'doc' | 'diff'>('doc');
export const sidebarOpen = writable(false);
export const reviewPanelOpen = writable(false);
/** The one revision on screen, picked in the sidebar or named by a link, or null for the
 *  latest text. A linked one can be HEAD. */
export const selectedRevision = writable<string | null>(null);
/** The revision whose own images the text on screen gets: `selectedRevision`, or null if
 *  the server can only send the latest ones. */
export const imageRevision = writable<string | null>(null);
export const diffRevisions = writable<[string, string] | null>(null);
/** How many revisions are picked in the sidebar's compare mode (0-2), so the
 *  diff area's empty state can name the same step as the sidebar. */
export const diffPickCount = writable(0);
// 'connecting' only before the first WebSocket attempt settles, so the top
// bar doesn't flash "offline" on every page load.
export const connectionStatus = writable<'connecting' | 'connected' | 'disconnected' | 'reconnecting'>('connecting');

/** The local server that no longer accepts this browser's session (it answered
 *  401), or null while all is well. */
export const signedOutOf = writable<'daemon' | 'serve' | null>(null);

/** Local ID of the open document (`/d/<id>` on `verso serve`), or null for the
 *  default document at `/` and for hosted documents. */
export const currentDocId = writable<string | null>(null);
/** Available documents in the workspace. */
export const workspaceDocs = writable<WorkspaceDoc[]>([]);

export const outlinePaneOpen = localStorageBool('outlinePaneOpen', false);
export const outlineItems = writable<OutlineItem[]>([]);
export const activeHeadingId = writable<string | null>(null);
/**
 * Whether the document's title heading (its first H1) is on screen in
 * reading mode. The top bar shows the title only once the heading scrolls
 * away, so it doesn't repeat the H1 right below it. DocumentView owns this
 * and sets false when the document has no H1.
 *
 * Defaults to true, and DocumentView resets it to true on unmount, so the
 * bar doesn't flash the title before a freshly mounted view seeds the real
 * value after its first render. The editor and diff view have no rendered
 * H1; the top bar shows the title there without consulting this store.
 */
export const titleHeadingInView = writable(true);

/** Contributor identity stored in localStorage. Null until the user provides it. */
export const contributorIdentity = localStorageJson<ContributorIdentity>('contributorIdentity', null);

/**
 * The identity writes are attributed to. A local server that finds an author
 * configured, as the CLI does, reports it on the document and attributes every
 * write to it, so it wins over anything the user entered; otherwise it's the
 * identity the user entered (persisted in `contributorIdentity`), or null when
 * the UI must ask.
 */
export interface EffectiveIdentity extends ContributorIdentity {
  /** True when the server found the identity configured, so it can't be changed here. */
  configured: boolean;
  /** Contributor ID of a configured identity. */
  id?: string;
  /** A configured identity comes from git config, so it may not be meant for verso. */
  fromGit?: boolean;
  /** Where a configured identity comes from, such as `git config`. */
  source?: string;
  /** For a configured identity: how to use another one for this document. */
  howToChange?: string;
}

function howToChange({ document_config }: DocAuthor): string {
  // Not "add an [author]": there can be one with a blank email, which counts as none.
  return `To use another author for this document, set the name and email under [author] in ${document_config}. `
    + 'This page shows the change when you come back to it.';
}

export function effectiveIdentityFor(
  d: Pick<Doc, 'author'> | null,
  entered: ContributorIdentity | null,
): EffectiveIdentity | null {
  if (d?.author) {
    const { id, name, email, source, source_name } = d.author;
    return {
      id, name, email, configured: true, fromGit: source === 'git', source: source_name, howToChange: howToChange(d.author),
    };
  }
  if (entered) return { name: entered.name, email: entered.email, configured: false };
  return null;
}

export const effectiveIdentity: Readable<EffectiveIdentity | null> = derived(
  [doc, contributorIdentity],
  ([d, entered]) => effectiveIdentityFor(d, entered),
);

/** Show `author` as the one configured for document `docId`, if that is still open. */
export function setDocAuthor(docId: string | null, author: DocAuthor | null) {
  const d = get(doc);
  if (!d || get(currentDocId) !== docId || JSON.stringify(d.author ?? null) === JSON.stringify(author)) return;
  doc.set({ ...d, author });
}

/** Whether to show all suggestion history (true) or pending-only (false). Shared across components; resets to false on page load. */
export const showSuggestionHistory = writable(false);

/** Whether to show resolved comment threads. Resets to false on page load. */
export const showResolvedComments = writable(false);

/**
 * Set to a suggestion to request DocumentView to scroll to and highlight its anchor.
 * DocumentView resets this to null after handling the request.
 */
export const scrollToAnchorRequest = writable<Suggestion | null>(null);

/**
 * Set to a comment ID to request DocumentView to scroll to its passage and open
 * its thread popover (a Review panel card click). DocumentView resets this to
 * null after handling the request.
 */
export const openThreadRequest = writable<string | null>(null);

/**
 * Set to a thread root comment ID to request ReviewPanel to scroll to and expand that thread.
 * ReviewPanel resets this to null after handling the request.
 */
export const reviewPanelScrollToThread = writable<string | null>(null);

/** Set to a suggestion ID to request ReviewPanel to scroll to its card. ReviewPanel resets this to null after handling the request. */
export const reviewPanelScrollToSuggestion = writable<string | null>(null);

/** Latest /api/sync-status snapshot, null while not yet fetched or when sync is unavailable. */
export const syncStatus = writable<SyncStatus | null>(null);

/** Whether the user has dismissed the most recent sync error banner. Reset whenever the error message changes. */
export const syncErrorDismissed = writable<string | null>(null);

/** Whether the document is open in source edit mode. */
export const editMode = writable(false);

/** Whether the source editor has unsaved changes relative to the loaded content. */
export const isDirty = writable(false);

/** Current content of the source editor while in edit mode. Null when the editor is not mounted. */
export const editorContent = writable<string | null>(null);

/**
 * Revision the source editor's content descends from: sent as `base_rev` on
 * save so the server can merge if HEAD has moved. Null when the editor is not
 * mounted.
 */
export const editorBaseRev = writable<string | null>(null);

/**
 * The text the source editor's unsaved changes are made against (its clean
 * baseline): sent as `base_content` on save so the local server can tell
 * whether the file changed on disk since. Null when the editor is not mounted.
 */
export const editorBaseContent = writable<string | null>(null);

/**
 * A save of the source editor's text that the server hasn't answered: sent again before
 * any newer text (see unconfirmedSave.ts). Null when there is none.
 */
export const editorUnconfirmedSave = writable<UnconfirmedSave | null>(null);

/**
 * Whether the file changed on disk (without a new revision) while the editor
 * held unsaved changes: 0 if not, otherwise a number that grows with each
 * such change, so a save can tell whether one arrived while it ran. Shown as
 * a notice; cleared once the editor is clean.
 */
export const diskChanged = writable(0);

/**
 * Bumped on every `doc` event the app handles, including ones that change
 * the text without moving HEAD. A fetch of the document records it first;
 * if it changed by the time the fetch is applied, a newer document already
 * arrived and the fetched one may be older.
 */
export const docEventGeneration = writable(0);

let diskChangeSeq = 0;
/** Show (or, with false, clear) the "File changed on disk" notice. */
export function markDiskChanged(on: boolean) {
  diskChanged.set(on ? ++diskChangeSeq : 0);
}

/**
 * Editor text a save is sending right now, null when no save is in flight.
 * Leaving edit mode mid-save uses it to hold back the "kept as a draft"
 * notice until the save's outcome is known.
 */
export const savingContent = writable<string | null>(null);

/**
 * Saves not yet settled: sent, or sent and still having their result fetched
 * and applied (TopBar's reconcileHead outlives savingContent). The reading
 * view holds a mode-switch place until this is 0.
 */
export const savesSettling = writable(0);

/**
 * Identifies the mounted source editor; drafts it writes carry it as
 * `origin`. Null when no editor is mounted. A save that finishes after its
 * editor closed uses it to tell that editor's draft from one written since
 * (another tab, or a later edit).
 */
export const editorDraftOrigin = writable<string | null>(null);

/**
 * The draft slot the mounted source editor writes, fixed when it mounted.
 * Null when no editor is mounted.
 */
export const editorDraftKey = writable<string | null>(null);

/** Ephemeral toast notifications. */
export const toasts = writable<Toast[]>([]);

let toastSeq = 0;
export function pushToast(message: string, ttlMs = 4000, action?: ToastAction, agent = false) {
  const id = ++toastSeq;
  toasts.update(list => [...list, { id, message, action, agent }]);
  setTimeout(() => {
    toasts.update(list => list.filter(t => t.id !== id));
  }, ttlMs);
}

/**
 * The place to restore after switching between Read and Edit, handed from
 * the view being unmounted to the one mounting (see modeSwitchAnchor.ts).
 * The mounting view reads and clears it.
 */
export const modeSwitchAnchor = writable<ModeSwitchAnchor | null>(null);

/** Read and clear `modeSwitchAnchor`; the anchor only if it was meant for `target`. */
export function takeModeSwitchAnchor(target: ModeSwitchAnchor['target']): ModeSwitchAnchor | null {
  const anchor = get(modeSwitchAnchor);
  modeSwitchAnchor.set(null);
  return anchor?.target === target ? anchor : null;
}
