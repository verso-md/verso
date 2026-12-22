const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];

/** "Aug 21, 2026" in local time, or null when `date` is invalid. */
export function shortDate(date: Date): string | null {
  if (Number.isNaN(date.getTime())) return null;
  return `${MONTHS[date.getMonth()]} ${date.getDate()}, ${date.getFullYear()}`;
}

/**
 * Time label for a revision row: always the date, year and 24h time
 * ("Aug 21, 2026, 14:24"), in local time, so every row in the list reads
 * the same way and old revisions say which year. Unparseable input is
 * returned as is.
 */
export function formatRevisionTime(dateStr: string): string {
  const date = new Date(dateStr);
  const day = shortDate(date);
  if (day === null) return dateStr;
  const hh = String(date.getHours()).padStart(2, '0');
  const mm = String(date.getMinutes()).padStart(2, '0');
  return `${day}, ${hh}:${mm}`;
}

/**
 * How long ago a comment or suggestion was made: relative within a day
 * ("just now", "5m ago", "3h ago"), then the date ("Aug 21, 2026"). Local
 * time. Unparseable input gives ''.
 */
export function formatAge(dateStr: string, now: Date = new Date()): string {
  const date = new Date(dateStr);
  const day = shortDate(date);
  if (day === null) return '';
  const seconds = Math.floor((now.getTime() - date.getTime()) / 1000);
  if (seconds < 60) return 'just now';
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m ago`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)}h ago`;
  return day;
}

/**
 * Full timestamp for a row's hover title: ISO 8601 in local time with the UTC
 * offset (e.g. "2026-08-21T14:24:05-07:00"), so it falls on the same day as
 * the visible label. Unparseable input is returned as is.
 */
export function fullTimestamp(dateStr: string): string {
  const date = new Date(dateStr);
  if (Number.isNaN(date.getTime())) return dateStr;
  const pad = (n: number) => String(n).padStart(2, '0');
  const offsetMin = -date.getTimezoneOffset();
  const sign = offsetMin >= 0 ? '+' : '-';
  const abs = Math.abs(offsetMin);
  return (
    `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}` +
    `T${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}` +
    `${sign}${pad(Math.floor(abs / 60))}:${pad(abs % 60)}`
  );
}

/**
 * Next compare-mode pick list after clicking `revId`:
 * - clicking a current pick removes it;
 * - with fewer than two picks, the click is added;
 * - with a full pair, the click starts a new comparison from that revision.
 */
export function nextComparePicks(picks: string[], revId: string): string[] {
  if (picks.includes(revId)) return picks.filter(id => id !== revId);
  if (picks.length < 2) return [...picks, revId];
  return [revId];
}

/**
 * After a revision is picked for viewing (not for Compare): on a phone the
 * history drawer covers the document and the "Viewing <rev>" strip, so close
 * it. Focus goes to the strip's "Back to latest" first, so closing doesn't
 * send it back to the toolbar; with no strip (back on HEAD) the panel returns
 * it to the History toggle. Returns whether the drawer was closed.
 */
export function closeDrawerAfterPick(opts: { narrow: boolean; stripButton: HTMLElement | null; close: () => void }): boolean {
  if (!opts.narrow) return false;
  opts.stripButton?.focus({ preventScroll: true });
  opts.close();
  return true;
}
