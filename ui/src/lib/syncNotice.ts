/** The parts of a `sync:merged` event that say what last-writer-wins settled. */
export interface SettledMerge {
  lwwCount: number;
  /** The revision whose text was discarded, if any. */
  lwwLoser: string | null;
  /** Too many lines changed to combine the two sides: one side's whole document was kept. */
  wholeDocument: boolean;
  assetConflictCount: number;
}

/**
 * What a sync's merge settled by last-writer-wins, for the reader to check:
 * one side's version isn't in the document any more. Null if nothing was.
 */
export function settledNotice(event: SettledMerge): string | null {
  const count = (n: number, noun: string) => (n > 0 ? [`${n} ${noun}${n === 1 ? '' : 's'}`] : []);
  const edits = event.wholeDocument ? [] : count(event.lwwCount, 'edit');
  const overlapped = [...edits, ...count(event.assetConflictCount, 'asset file')];
  const notices: string[] = [];
  if (event.wholeDocument) {
    notices.push('Too many lines changed to combine the two versions; the later one replaced the whole document');
  }
  if (overlapped.length > 0) notices.push(`${overlapped.join(' and ')} overlapped; the later version was kept`);
  if (notices.length === 0) return null;
  // Same length as the hashes in the history sidebar.
  if (event.lwwLoser) notices.push(`The discarded text is in revision ${event.lwwLoser.slice(0, 8)}`);
  return notices.join('. ');
}
