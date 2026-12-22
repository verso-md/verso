/**
 * The reader's own last Accept, Reject, Undo, or Resolve from a popover,
 * and the comments or suggestions it acted on. DocumentView uses it to tell
 * a highlight the reader removed from one a remote update removed: only the
 * former may move focus into the review panel.
 */

let last: { ids: Set<string>; at: number } | null = null;

/** Record that the reader just acted on `ids` (comment or suggestion ids). */
export function noteAnnotationAction(ids: Iterable<string>, now = performance.now()): void {
  last = { ids: new Set(ids), at: now };
}

/**
 * Whether the reader acted on any of `ids` within `windowMs`. Consumes the
 * record, so one action answers yes once. The window covers the redraw after
 * an Accept, which can wait on the document update.
 */
export function takeAnnotationAction(ids: Iterable<string>, windowMs = 3000, now = performance.now()): boolean {
  const rec = last;
  if (!rec || now - rec.at > windowMs) return false;
  for (const id of ids) {
    if (rec.ids.has(id)) {
      last = null;
      return true;
    }
  }
  return false;
}
