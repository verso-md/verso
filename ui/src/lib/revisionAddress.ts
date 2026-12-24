// Links to one exact revision: `?rev=<id>` in a document's address (protocol §3.5).
import { parseCommentFragment, parseSuggestionFragment } from './anchor';

const isRev = (parameter: string) => new URLSearchParams(parameter).has('rev');

/** The `rev` parameters of a query, as written: `rev=…`, or '' if there are none. */
export function revisionQuery(search: string): string {
  return search.replace(/^\?/, '').split('&').filter(isRev).join('&');
}

/** `search` without `rev`, and otherwise as written. */
export function withoutRevision(search: string): string {
  const rest = search.replace(/^\?/, '').split('&').filter(p => p && !isRev(p)).join('&');
  return rest && `?${rest}`;
}

/** The page's address as one to share, which means the latest revision. */
export function addressOfLatest(): string {
  const { origin, pathname, search, hash } = window.location;
  return origin + pathname + withoutRevision(search) + hash;
}

/**
 * A link to exactly the revision `revId` (its full ID) of the hosted document at `base`,
 * with the name that the page's own address has, if any. Nothing else of the address
 * belongs in it: a place in the text may not be in that revision.
 */
export function addressOfRevision(base: string, revId: string): string {
  const { origin, pathname } = window.location;
  const name = pathname.startsWith(`${base}/`) ? pathname.slice(base.length).match(/^\/[^/]+/)?.[0] ?? '' : '';
  return `${origin}${base}${name}?rev=${revId}`;
}

/**
 * Take `rev` out of the address, because what is shown is no longer what it names.
 * With `push`, Back returns to the link.
 */
export function dropRevisionFromAddress(how: 'push' | 'replace'): void {
  if (!revisionQuery(window.location.search)) return;
  if (how === 'push') window.history.pushState(null, '', addressOfLatest());
  else window.history.replaceState(window.history.state, '', addressOfLatest());
}

/**
 * The values of `rev` in the address. More than one is an error, but not one to
 * notice here. A link to a comment or suggestion opens the latest revision, which is
 * where those are, so `rev` is taken out of such an address.
 */
export function revisionsInAddress(): string[] {
  const { search, hash } = window.location;
  if (parseCommentFragment(hash) || parseSuggestionFragment(hash)) {
    dropRevisionFromAddress('replace');
    return [];
  }
  return new URLSearchParams(search).getAll('rev');
}
