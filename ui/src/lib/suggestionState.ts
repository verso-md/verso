import { HttpError, writeErrorMessage } from './api';
import type { Suggestion } from './types';

/** Why a pending suggestion can't be accepted, from its anchor state
 *  (spec §16.2), or null when it can. Shown inline in place of the Accept
 *  button, so every reader sees it (not a hover-only tooltip). */
export function detachedAnchor(s: Pick<Suggestion, 'anchor_state'>): string | null {
  switch (s.anchor_state) {
    case 'stale':
      return "This suggestion's text, or the text around it, changed since it was written; reject it or re-suggest.";
    case 'orphaned':
      return 'The text this suggestion replaces is no longer in the document; reject it or re-suggest.';
    default:
      return null;
  }
}

/** Reader-facing copy for the server's reasons for refusing an accept or
 *  reject (409/422 bodies from serve.rs and the hosted server). */
const REASONS: [RegExp, string][] = [
  [/\bstale\b/, "This suggestion's text, or the text around it, changed since it was written; reject it or re-suggest."],
  [/\borphaned\b|anchor no longer present/, "The text this suggestion replaces is no longer in the document; reject it or re-suggest."],
  [/already accepted/, 'This suggestion was already accepted.'],
  [/already rejected/, 'This suggestion was already rejected.'],
  [/no longer applies/, 'An overlapping suggestion was accepted, so this one no longer applies.'],
  [/not found or not pending/, 'This suggestion is no longer pending.'],
  [/empty anchor/, "This suggestion marks no text, so it can't be accepted; reject it."],
  [/concurrent writers/, 'Someone else changed this document at the same time; try again.'],
];

/** A status a suggestion can have once it is no longer pending. */
export type ResolvedStatus = 'accepted' | 'rejected' | 'not_applicable';

/** The status a refused accept or reject says the suggestion already has
 *  (409 "already accepted" / "already rejected" / "no longer applies"), so the
 *  UI can show it instead of rolling back to pending; null when the refusal
 *  doesn't say. */
export function resolvedStatusFromError(e: unknown): ResolvedStatus | null {
  if (!(e instanceof HttpError) || e.status !== 409 || !e.reason) return null;
  if (/already accepted/.test(e.reason)) return 'accepted';
  if (/already rejected/.test(e.reason)) return 'rejected';
  if (/no longer applies/.test(e.reason)) return 'not_applicable';
  return null;
}

/** The anchor state a refused accept says the suggestion has (409 "is stale"
 *  / "is orphaned"), so the UI can stop offering Accept when it missed the
 *  re-anchoring update; null when the refusal doesn't say. */
export function detachedStateFromError(e: unknown): 'stale' | 'orphaned' | null {
  if (!(e instanceof HttpError) || e.status !== 409 || !e.reason) return null;
  if (/suggestion is stale\b/.test(e.reason)) return 'stale';
  if (/suggestion is orphaned\b/.test(e.reason)) return 'orphaned';
  return null;
}

/** The message for a failed accept or reject: the server's reason when it
 *  refused the request (4xx with an `error` body), else `writeErrorMessage`. */
export function suggestionActionErrorMessage(e: unknown, fallback: string): string {
  if (e instanceof HttpError && e.reason && e.status >= 400 && e.status < 500) {
    const known = REASONS.find(([re]) => re.test(e.reason!));
    if (known) return known[1];
    const r = e.reason.trim();
    return r.charAt(0).toUpperCase() + r.slice(1) + (/[.!?]$/.test(r) ? '' : '.');
  }
  return writeErrorMessage(e, fallback);
}

/** The message for a failed Undo (reopening a rejected suggestion). */
export function undoErrorMessage(e: unknown): string {
  if (e instanceof HttpError && e.status === 403) return 'Not permitted.';
  // Local serve accepts only pending suggestions, so it refuses to reopen one.
  if (resolvedStatusFromError(e) === 'rejected') return "This server can't reopen a rejected suggestion.";
  return suggestionActionErrorMessage(e, 'Failed to undo.');
}

/** What a refused accept or reject says about the suggestion: the status
 *  and/or anchor state it names. Empty when the refusal says neither. */
export function refusalPatch(e: unknown): Partial<Pick<Suggestion, 'status' | 'anchor_state'>> {
  const status = resolvedStatusFromError(e);
  const anchorState = detachedStateFromError(e);
  return { ...(status ? { status } : {}), ...(anchorState ? { anchor_state: anchorState } : {}) };
}

/** `all` with `patch` applied to `record`, only if `record` (by identity) is
 *  still in it. A WS event or refetch replaces the object, and its data is
 *  newer than a response to a request sent before it arrived. Comparing
 *  `last_modified` isn't enough: re-anchoring changes `anchor_state` without
 *  bumping it. Returns `all` itself when nothing changes. */
export function patchIfUnreplaced(
  all: Suggestion[],
  record: Suggestion | undefined,
  patch: Partial<Suggestion>,
): Suggestion[] {
  if (!record || Object.keys(patch).length === 0 || !all.includes(record)) return all;
  return all.map(s => (s === record ? { ...s, ...patch } : s));
}

/** `rows` with each row in `heldAfter` moved back below the row that was
 *  above it when it was held (first when that was null), so a row a refusal
 *  resolved stays where the reader left it instead of re-sorting under the
 *  pointer. A held row follows that row, not its old neighbors: if the row
 *  above is re-anchored far away, the held row moves with it (until the
 *  panel is reopened). A held row whose row above is gone keeps its place in
 *  `rows`.
 *  Returns `rows` itself when no row is held. */
export function keepHeldRows<T extends { id: string }>(
  rows: T[],
  heldAfter: Record<string, string | null>,
): T[] {
  // A row held below one that is gone isn't held: it stays in the sorted
  // base with the unheld rows, so it is never spliced into a held group.
  const present = new Set(rows.map(r => r.id));
  const isHeld = (id: string) =>
    Object.hasOwn(heldAfter, id) && (heldAfter[id] === null || present.has(heldAfter[id]!));
  const held = rows.filter(r => isHeld(r.id));
  if (held.length === 0) return rows;
  const out = rows.filter(r => !isHeld(r.id));
  // Place a held row only once the row it follows is placed, so a chain of
  // held rows keeps its order. Rows held below the same row go in `rows`
  // order: each after the ones already placed there.
  const placed = new Set<string>();
  const place = (r: T, at: number, above: string | null) => {
    while (at < out.length && placed.has(out[at].id) && heldAfter[out[at].id] === above) at++;
    out.splice(at, 0, r);
    placed.add(r.id);
  };
  let pending = held;
  while (pending.length > 0) {
    const next = pending.filter(r => {
      const above = heldAfter[r.id];
      const at = above === null ? 0 : out.findIndex(x => x.id === above) + 1;
      if (above !== null && at === 0) return true;
      place(r, at, above);
      return false;
    });
    if (next.length === pending.length) {
      // A cycle (each waits on another): release its first row to its sorted
      // place, past any held rows already there, and resume so the rest
      // follow it.
      const [r, ...rest] = next;
      let at = Math.min(rows.indexOf(r), out.length);
      while (at < out.length && placed.has(out[at].id)) at++;
      out.splice(at, 0, r);
      placed.add(r.id);
      pending = rest;
      continue;
    }
    pending = next;
  }
  return out;
}

/** Watch, until `stop()`, for the reader leaving `scope`: a press or focus
 *  outside it. Focus that drops to <body> fires no focusin, so a refused
 *  action can't otherwise tell "the focused button was removed" from "the
 *  reader clicked plain document text while the request was in flight" (see
 *  panelFocus). `scope` is read per event: a row can unmount and remount. */
export function watchLeave(scope: () => Element | null | undefined): { left: () => boolean; stop: () => void } {
  let left = false;
  const onEvent = (e: Event) => {
    const s = scope();
    if (!(e.target instanceof Node) || !s?.contains(e.target)) left = true;
  };
  document.addEventListener('pointerdown', onEvent, true);
  document.addEventListener('focusin', onEvent, true);
  return {
    left: () => left,
    stop() {
      document.removeEventListener('pointerdown', onEvent, true);
      document.removeEventListener('focusin', onEvent, true);
    },
  };
}

/** Whether keyboard focus has dropped to the page: the focused control was
 *  removed (or disabled) and nothing else took focus. */
export function focusDropped(): boolean {
  const a = document.activeElement;
  return !a || a === document.body;
}
