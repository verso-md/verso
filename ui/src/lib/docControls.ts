// Which top-bar document controls apply, and why one is unavailable.
//
// Kept apart from TopBar.svelte so the rules can be tested without a DOM.

import { AuthorChangedError, DocumentFullError, HttpError, RateLimitedError } from './api';

export type ConnectionState = 'connecting' | 'connected' | 'disconnected' | 'reconnecting';

/**
 * Whether the server can't be reached. Only the settled "offline" state
 * counts: "reconnecting" covers the first few retries after a drop, which
 * usually recover before the reader notices, and "connecting" is page load.
 */
export function isOffline(status: ConnectionState): boolean {
  return status === 'disconnected';
}

/**
 * Which document controls the top bar shows. A read-only document (the
 * hosted landing page, spec, and install guide) can't be edited, saved, or
 * commented on, and has a single seeded revision, so edit, save, history, and
 * review would do nothing there.
 */
export function visibleControls(readOnly: boolean): { edit: boolean; save: boolean; history: boolean; review: boolean } {
  const writable = !readOnly;
  return { edit: writable, save: writable, history: writable, review: writable };
}

export const EDIT_BLOCKED_REASON = 'Viewing one revision. Go back to latest to edit.';
export const EDIT_OFFLINE_REASON = "Offline. Editing is unavailable until the server can be reached.";
export const SAVE_OFFLINE_REASON = "Offline. Your changes are kept here; save once the connection is back.";

/**
 * Why the Edit button can't enter edit mode right now, or null when it can.
 * Leaving edit mode is always allowed, so an edit already open stays usable
 * (and its unsaved text stays put) while offline.
 */
export function editBlockedReason(opts: { editMode: boolean; viewingFixedRevision: boolean; offline: boolean }): string | null {
  if (opts.editMode) return null;
  if (opts.viewingFixedRevision) return EDIT_BLOCKED_REASON;
  if (opts.offline) return EDIT_OFFLINE_REASON;
  return null;
}

/** Title for the Save button, and whether it is disabled. */
export function saveState(opts: { editMode: boolean; saving: boolean; dirty: boolean; offline: boolean }): { disabled: boolean; title: string } {
  if (!opts.editMode) return { disabled: true, title: 'Save is available in edit mode' };
  if (opts.saving) return { disabled: true, title: 'Saving…' };
  if (!opts.dirty) return { disabled: true, title: 'No unsaved changes' };
  if (opts.offline) return { disabled: true, title: SAVE_OFFLINE_REASON };
  return { disabled: false, title: 'Save (⌘S)' };
}

/**
 * The quiet confirmation shown after a save, as ' · '-separated parts; only
 * the first shows on narrow screens. `revId` is null when the server had
 * nothing new to commit. `merged` says what else the save took in: changes
 * made to the file on disk, or revisions committed since the editor loaded
 * (another tab, or `verso commit` from a shell).
 */
export function savedMessage(revId: string | null, merged: 'disk' | 'revisions' | null = null): string {
  if (!revId) return 'Saved · no changes';
  const what = merged === 'disk' ? 'merged with changes on disk · '
    : merged === 'revisions' ? 'merged with newer changes · '
    : '';
  return `Saved · ${what}revision ${revId.slice(0, 8)}`;
}

export const SAVE_FAILED_OFFLINE = "You're offline. Your edits are kept here and will save when you're back.";
export const SAVE_FAILED_UNREACHABLE = "Couldn't reach the server. Your edits are kept here. Try again.";

/** What a failed save tells the user, and what it offers. */
export interface SaveFailure {
  message: string;
  /** Show a Retry button: trying again could work. */
  retry: boolean;
  /** Save again on its own once the connection is back. */
  retryOnReconnect: boolean;
}

/**
 * Turn a save error into plain words. `fetch` rejects with a TypeError
 * ("Failed to fetch", "Load failed", "NetworkError…") when the request
 * never got an answer: offline if the browser or the live connection says
 * so, otherwise the server is unreachable. A response that isn't OK says
 * what the server said. A full document or storage won't take a retry.
 */
export function saveFailure(
  err: unknown,
  opts: { online: boolean; connection: ConnectionState },
): SaveFailure {
  if (err instanceof TypeError) {
    if (!opts.online || isOffline(opts.connection)) {
      return { message: SAVE_FAILED_OFFLINE, retry: true, retryOnReconnect: true };
    }
    return { message: SAVE_FAILED_UNREACHABLE, retry: true, retryOnReconnect: false };
  }
  // Its own words: says the document is read-only and how to export it.
  if (err instanceof DocumentFullError) return { message: err.message, retry: false, retryOnReconnect: false };
  // Its own words: says when to try again.
  if (err instanceof RateLimitedError) return { message: err.message, retry: true, retryOnReconnect: false };
  if (err instanceof AuthorChangedError) return { message: err.message, retry: true, retryOnReconnect: false };
  if (err instanceof HttpError) {
    const what = err.reason
      ? `The server couldn't save your edits: ${withStop(err.reason)}`
      : `The server couldn't save your edits (error ${err.status}).`;
    return { message: `${what} They're kept here. Try again.`, retry: true, retryOnReconnect: false };
  }
  return { message: "Couldn't save your edits. They're kept here. Try again.", retry: true, retryOnReconnect: false };
}

function withStop(s: string): string {
  const t = s.trim();
  return /[.!?]$/.test(t) ? t : `${t}.`;
}

/**
 * Whether the editor losing focus should save on its own. Not when focus
 * goes to the Save button or a save popover (they save with a prompt), nor
 * while a save backdrop is up (clicking it gives no related target). And
 * not when a link is clicked: leaving the page must never commit a
 * revision as a side effect. The draft keeps the text instead, and it comes
 * back on the next edit.
 *
 * `relatedTarget` is where focus went (keyboard, and clicks in browsers that
 * focus links and buttons); `pointerTarget` is what the last pointer press
 * landed on, since Safari doesn't focus a clicked link or button and
 * reports no related target. A link reached by keyboard counts too: the
 * save would land before the link is followed, so tabbing to it and
 * pressing Enter would still commit on the way out.
 */
export function blurShouldAutosave(opts: {
  relatedTarget: Element | null;
  pointerTarget: Element | null;
  backdropPresent: boolean;
}): boolean {
  if (opts.backdropPresent) return false;
  const skip = 'a[href], .save-wrapper, .save-popover, .error-popover';
  return !opts.relatedTarget?.closest(skip) && !opts.pointerTarget?.closest(skip);
}
