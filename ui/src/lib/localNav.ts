// Navigation between documents when `verso serve` runs locally.
//
// Hosted (vso.pub or another server), Home is the recently visited
// documents list the server renders at /home. On vso.pub the verso mark is
// the Home link, so there is no separate button. Locally there is no such page:
// Home is the list of documents being served, and only shows when there is
// more than one (a workspace, or a directory holding several documents), or
// on the daemon.
import { docBase } from './api';
import type { WorkspaceDoc } from './types';

/** This page: the local document list, or the hosted home page. */
export const IS_LOCAL_HOME = isLocalHome({
  mode: window.__VERSO_MODE__,
  api: window.__VERSO_API__,
  pathname: window.location.pathname,
});
export const IS_HOME_PAGE = window.__VERSO_MODE__ === 'home' || IS_LOCAL_HOME;

/** Whether this page is the local document list (`/home` on `verso serve`). */
export function isLocalHome(opts: { mode: string | undefined; api: string | undefined; pathname: string }): boolean {
  return opts.mode !== 'home' && !opts.api && opts.pathname.replace(/\/+$/, '') === '/home';
}

/**
 * What the Home button shows, or null to leave it out. Locally its label
 * counts the documents, so it doubles as the sign that there are others.
 * Where labels are hidden (narrow screens) the icon shows alone; a bare
 * number beside it read as noise. The daemon's Home has more than the list, so
 * there it shows for a single document too. On vso.pub the verso mark links home
 * instead.
 */
export function homeButton(opts: { vsoPub?: boolean; hosted: boolean; daemon?: boolean; docCount: number }): { label: string; title: string } | null {
  if (opts.vsoPub) return null;
  if (opts.hosted) return { label: 'home', title: 'Home' };
  if (opts.docCount > 1) {
    return { label: `${opts.docCount} docs`, title: `All documents (${opts.docCount})` };
  }
  if (opts.daemon) return { label: 'home', title: 'Home' };
  return null;
}

/** Whether a server that lists these documents is the daemon. All others have a
 *  default document. */
export function isDaemonList(docs: WorkspaceDoc[]): boolean {
  return docs.length > 0 && !docs.some(d => d.default);
}

/** URL of a served document. Every one, the default included, is under
 *  `/d/<local_id>`: in a `--workspace` tree `/` is this list, not the default
 *  document. */
export function docHref(d: WorkspaceDoc): string {
  return docBase(d.local_id);
}

/** The document's file path within the served directory, e.g. `designs/auth.md`. */
export function docFilePath(d: WorkspaceDoc): string {
  const slash = d.path.lastIndexOf('/');
  return slash === -1 ? d.filename : `${d.path.slice(0, slash)}/${d.filename}`;
}
