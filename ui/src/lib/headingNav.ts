// Stepping between headings with [ and ].

/**
 * The heading `[`/`]` should move to. Steps from `anchorId` (the heading the
 * last keypress moved to) when it is still in the list, otherwise from
 * `activeId` (what the reader is looking at). Returns null at either end.
 */
export function stepHeading(
  ids: string[],
  anchorId: string | null,
  activeId: string | null,
  dir: 1 | -1,
): string | null {
  let from = anchorId ? ids.indexOf(anchorId) : -1;
  if (from < 0) from = activeId ? ids.indexOf(activeId) : -1;
  const next = from + dir;
  if (from < 0 && dir === 1) return ids[0] ?? null;
  if (from < 0) return null;
  return next >= 0 && next < ids.length ? ids[next] : null;
}
