import type { Revision } from './types';

/**
 * Whether `candidate` (a HEAD learned from a save) should replace `current`
 * (the newest HEAD the client already shows or has buffered). Decided by
 * ancestry over `revisions`, not arrival order, so a delayed HTTP response
 * can't roll back a newer revision that arrived over the WebSocket, even
 * after a connection gap that dropped the echo of our own commit.
 *
 * `revisions` must have been fetched after `candidate` became HEAD, so it
 * contains `candidate`. A `current` missing from it was committed later
 * still, so it is the newer one.
 */
export function isNewerHead(candidate: string, current: string | null, revisions: Revision[]): boolean {
  if (current === null) return true;
  if (candidate === current) return false;
  const byId = new Map(revisions.map(r => [r.rev_id, r]));
  if (!byId.has(current)) return false;
  // Not newer if it is an ancestor of what is already shown.
  const seen = new Set<string>();
  const stack = [current];
  while (stack.length > 0) {
    const id = stack.pop()!;
    if (id === candidate) return false;
    if (seen.has(id)) continue;
    seen.add(id);
    stack.push(...(byId.get(id)?.parents ?? []));
  }
  return true;
}

/**
 * How a `doc` event that arrives while the editor has unsaved changes bears
 * on the "File changed on disk" notice. `known` is the newest document the
 * client has (buffered or shown), `baseline` the text the editor's changes
 * are made against. Same HEAD with different text means the file was edited
 * outside the editor: a commit, including our own save, moves HEAD.
 * Returns whether to show the notice, or null to leave it as it is.
 */
export function diskChangeNotice(
  event: { content: string; head: string | null },
  known: { content: string; head: string | null } | null,
  baseline: string | null,
): boolean | null {
  if (!known || event.head !== known.head || event.content === known.content) return null;
  // Changed back to what the editor started from: nothing to merge.
  return event.content !== baseline;
}
