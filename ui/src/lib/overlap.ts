import type { Contributor, Revision } from './types';
import type { SaveMerge } from './api';
import { contributorLabel, knownName, type AuthorLabel } from './contributor';

function ancestors(id: string, byId: Map<string, Revision>): Set<string> {
  const seen = new Set<string>();
  const stack = [id];
  while (stack.length > 0) {
    const current = stack.pop()!;
    if (seen.has(current)) continue;
    seen.add(current);
    stack.push(...(byId.get(current)?.parents ?? []));
  }
  return seen;
}

/**
 * Labels of those who wrote the other side of a merged save: authors of
 * the revisions reachable from `otherRev` but not from `baseRev`, skipping
 * auto-merges (`verso-merge` is not a person). Newest first, deduplicated;
 * unknown contributors are left out, but not an agent whose person has no name.
 */
export function editorsSince(
  otherRev: string,
  baseRev: string,
  revisions: Revision[],
  contributors: Contributor[],
): AuthorLabel[] {
  const byId = new Map(revisions.map(r => [r.rev_id, r]));
  const before = ancestors(baseRev, byId);
  const editors: AuthorLabel[] = [];
  const revs = [...ancestors(otherRev, byId)]
    .filter(id => !before.has(id))
    .map(id => byId.get(id))
    .filter((r): r is Revision => r !== undefined && r.contributor !== 'verso-merge')
    .sort((a, b) => b.created_at.localeCompare(a.created_at));
  for (const r of revs) {
    const editor = contributorLabel(r.contributor, contributors);
    if (!editor.agent && !knownName(r.contributor, contributors)) continue;
    if (!editors.some(e => e.label === editor.label)) editors.push(editor);
  }
  return editors;
}

/**
 * The overlap toast for a save that last-writer-wins resolved, or null if
 * nothing was discarded. `head` is the merge revision, `baseRev` the revision
 * the saved content was loaded from.
 */
export function overlapToast(
  merge: SaveMerge,
  head: string,
  baseRev: string,
  revisions: Revision[],
  contributors: Contributor[],
): { message: string; actionLabel: string; loser: string; agent: boolean } | null {
  const loser = merge.lww_loser;
  if (merge.lww === 0 || !loser) return null;
  const yoursLost = loser === merge.client_rev;
  // The other side is the merge parent that isn't the client's revision.
  const otherRev = yoursLost
    ? revisions.find(r => r.rev_id === head)?.parents.find(p => p !== merge.client_rev) ?? null
    : loser;
  const editors = otherRev ? editorsSince(otherRev, baseRev, revisions, contributors) : [];
  const names = editors.map(e => e.label);
  const agent = editors.some(e => e.agent);
  const who = names.length === 0
    ? 'someone else'
    : names.length === 1
      ? names[0]
      : `${names.slice(0, -1).join(', ')} and ${names[names.length - 1]}`;
  if (merge.whole_document) {
    const tooMany = `Too many lines changed to combine your save with an edit by ${who}`;
    return yoursLost
      ? { message: `${tooMany}. Their whole document was kept, without your changes`, actionLabel: 'View your version', loser, agent }
      : { message: `${tooMany}. Your whole document was kept, without their changes`, actionLabel: 'View their version', loser, agent };
  }
  return yoursLost
    ? { message: `Your save overlapped an edit by ${who}. Theirs was kept`, actionLabel: 'View your version', loser, agent }
    : { message: `Your save overlapped an edit by ${who}. Yours was kept`, actionLabel: 'View their version', loser, agent };
}
