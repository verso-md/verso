/**
 * Order full-list writes so a response can't overwrite one fetched later.
 *
 * Several loaders replace a whole list (comments, suggestions): a document
 * load, the `review` refetch, the `sync:merged` refresh. Each takes a ticket
 * with `begin()` before it fetches and writes through `apply`, which drops
 * the write if a loader that began later has already written. Writes from
 * the same ticket, or from tickets in order, all go through.
 */
export function latestWins() {
  let issued = 0;
  let applied = 0;
  return {
    begin(): number {
      return ++issued;
    },
    /** Run `write` unless a later ticket already wrote. Returns whether it ran. */
    apply(ticket: number, write: () => void): boolean {
      if (ticket < applied) return false;
      applied = ticket;
      write();
      return true;
    },
  };
}
