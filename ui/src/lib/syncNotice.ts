/**
 * What a sync's merge settled by last-writer-wins, for the reader to check:
 * one side's version isn't in the document any more. Null if nothing was.
 */
export function settledNotice(event: { lwwCount: number; assetConflictCount: number }): string | null {
  const count = (n: number, noun: string) => (n > 0 ? [`${n} ${noun}${n === 1 ? '' : 's'}`] : []);
  const settled = [...count(event.lwwCount, 'edit'), ...count(event.assetConflictCount, 'asset file')];
  if (settled.length === 0) return null;
  return `${settled.join(' and ')} overlapped; the later version was kept`;
}
