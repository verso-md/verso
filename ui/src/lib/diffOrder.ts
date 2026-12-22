import type { Revision } from './types';

/** True if `ancestorId` is an ancestor of (or equal to) `id`, walking `parents` links. */
function isAncestor(ancestorId: string, id: string, byId: Map<string, Revision>): boolean {
  const visited = new Set<string>();
  const stack = [id];
  while (stack.length > 0) {
    const current = stack.pop()!;
    if (current === ancestorId) return true;
    if (visited.has(current)) continue;
    visited.add(current);
    const rev = byId.get(current);
    if (rev) stack.push(...rev.parents);
  }
  return false;
}

/**
 * The "previous" revision for compare-mode seeding: `parents[0]` (index 0),
 * mirroring git's "first parent" convention for merges. Note verso stores
 * `parents` sorted lexicographically rather than by merge side, so for a
 * merge revision this is its lexicographically-smaller parent, not
 * necessarily the branch that was "current" at merge time. Returns `null`
 * if `revId` is unknown or has no parents (root revision).
 */
export function firstParent(revId: string, revisions: Revision[]): string | null {
  const rev = revisions.find(r => r.rev_id === revId);
  return rev?.parents[0] ?? null;
}

/**
 * Order two revisions older-first, regardless of the order they're passed in.
 * If one is an ancestor of the other, ancestry wins (causal order). Otherwise
 * (divergent branches), fall back to `created_at`.
 */
export function chronologicalOrder(aId: string, bId: string, revisions: Revision[]): [string, string] {
  if (aId === bId) return [aId, bId];
  const byId = new Map(revisions.map(r => [r.rev_id, r]));
  if (isAncestor(aId, bId, byId)) return [aId, bId];
  if (isAncestor(bId, aId, byId)) return [bId, aId];
  const a = byId.get(aId);
  const b = byId.get(bId);
  if (a && b) {
    const aTime = Date.parse(a.created_at);
    const bTime = Date.parse(b.created_at);
    if (!Number.isNaN(aTime) && !Number.isNaN(bTime) && aTime !== bTime) {
      return aTime < bTime ? [aId, bId] : [bId, aId];
    }
  }
  // Timestamps tied or unparseable — break the tie with an order-independent
  // comparison so the same pair always yields the same result regardless of
  // click order.
  return aId < bId ? [aId, bId] : [bId, aId];
}
