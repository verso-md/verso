// Link clicks inside rendered documents (the document view and the Compare prose
// view): relative links to other workspace documents navigate inside the SPA.
// A link resolves like a file path, against the directory holding the current
// document, and may name the document with or without its `.md` suffix.
import { get } from 'svelte/store';
import { docBase, getWorkspaceDocs } from './api';
import { revisionQuery } from './revisionAddress';
import { currentDocId, workspaceDocs } from './stores';
import type { WorkspaceDoc } from './types';

/** Bumped by each click on a document link, so only the latest one is followed. */
let linkClickGeneration = 0;

/**
 * Intercept clicks on links within the rendered document.
 * If the link points to another verso document in the workspace, navigate via SPA.
 */
export function handleWorkspaceLinkClick(e: MouseEvent) {
  // Only intercept unmodified left-clicks
  if (e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;

  const anchor = (e.target as HTMLElement)?.closest?.('a[href]') as HTMLAnchorElement | null;
  if (!anchor) return;

  // Respect target and download attributes
  if (anchor.hasAttribute('download') || (anchor.target && anchor.target !== '_self')) return;

  let href = anchor.getAttribute('href');
  if (!href) return;
  // Rendering put the document's own prefix on relative links (see
  // `rewriteRelativeUrls`); take it off to see the link as written.
  const prefix = `${docBase(get(currentDocId))}/`;
  if (prefix !== '/' && href.startsWith(prefix)) href = href.slice(prefix.length);
  // A `../` link was resolved to a path within the served directory instead.
  const fromRoot = get(currentDocId) !== null && href.startsWith('/d/');
  if (fromRoot) href = href.slice('/d/'.length);

  // Skip external links (http://, https://, mailto:, etc.)
  if (/^[a-z][a-z0-9+.-]*:/i.test(href)) return;
  // Skip pure fragment links (handled by hashchange), and root-absolute,
  // protocol-relative and query-only links: they aren't relative document links.
  if (href.startsWith('#') || href.startsWith('/') || href.startsWith('?')) return;

  // Parse the href into path and fragment, dropping any query but the revision it names
  const [beforeHash, fragment] = href.split('#', 2);
  const rev = revisionQuery(beforeHash.split('?').slice(1).join('?'));
  const suffix = (rev && `?${rev}`) + (fragment ? `#${fragment}` : '');
  let pathPart = beforeHash.split('?', 1)[0];
  try {
    pathPart = decodeURIComponent(pathPart);
  } catch {
    // Malformed escape: match it as written
  }
  if (pathPart === '' || pathPart === '.' || pathPart === './') return;

  const wsDocs = get(workspaceDocs);
  // Outside workspace mode, let the browser handle it normally
  if (wsDocs.length === 0) return;

  // The open document's path; the default one, served at `/`, has no
  // currentDocId.
  const openId = get(currentDocId);
  const curPath = wsDocs.find(d => (openId === null ? d.default : d.local_id === openId))?.path ?? '';
  const resolvedPath = resolveDocLink(fromRoot ? '' : curPath, pathPart, wsDocs.map(d => d.path));
  if (resolvedPath === null) return; // a file (image, PDF, ...): the browser fetches it

  const generation = ++linkClickGeneration;
  const target = wsDocs.find(d => d.path === resolvedPath);
  if (target) {
    e.preventDefault();
    navigateToDoc(target.local_id, suffix);
  } else if (!fromRoot) {
    // Looks like a document link, but there's no such document in the list
    e.preventDefault();
    void retryWithFreshDocs(anchor, resolvedPath, suffix, openId, generation);
  }
}

/** `suffix`: what follows the document in the address, `?rev=…` and `#…`, each if any. */
function navigateToDoc(docId: string, suffix: string) {
  window.dispatchEvent(new CustomEvent('verso:navigate', { detail: { docId, suffix } }));
}

/**
 * Follow a link to a document missing from the list the page loaded with. The
 * daemon's list grows while it runs, so ask again before saying "not found".
 * Does nothing if the reader clicked another document link while it was asking.
 */
async function retryWithFreshDocs(
  anchor: HTMLElement,
  path: string,
  suffix: string,
  openId: string | null,
  generation: number,
) {
  let docs: WorkspaceDoc[] | null = null;
  try {
    docs = await getWorkspaceDocs();
  } catch {
    // Server unreachable: go by the list we have
  }
  // A later click superseded this one; its list may be newer than ours too
  if (generation !== linkClickGeneration) return;
  if (docs) workspaceDocs.set(docs);
  // The reader has moved to another document meanwhile
  if (get(currentDocId) !== openId) return;
  const target = get(workspaceDocs).find(d => d.path === path);
  if (target) navigateToDoc(target.local_id, suffix);
  else showLinkNotFound(anchor, path);
}

/**
 * Resolve a relative link from the document keyed `docKey` (e.g.
 * `designs/spec`, for `designs/spec.md`) to a document key, or null when the
 * link names some other kind of file. The link is relative to the document's
 * directory (`designs/`), and a trailing `.md` is optional. A dotted name
 * (`spec.v2`) is a document only if it is one of `knownKeys`.
 */
export function resolveDocLink(docKey: string, link: string, knownKeys: readonly string[] = []): string | null {
  let target = link.replace(/\/+$/, '');
  const last = target.slice(target.lastIndexOf('/') + 1);
  const slash = docKey.lastIndexOf('/');
  const dir = slash === -1 ? '.' : docKey.slice(0, slash);
  if (/\.md$/i.test(last)) {
    target = target.slice(0, -3);
  } else if (last.includes('.') && last !== '.' && last !== '..') {
    const resolved = resolvePath(dir, target);
    return knownKeys.includes(resolved) ? resolved : null;
  }
  return resolvePath(dir, target);
}

/** Show a brief "document not found" tooltip near the clicked link. */
function showLinkNotFound(anchor: HTMLElement, path: string) {
  const existing = document.querySelector('.verso-link-hint');
  if (existing) existing.remove();

  const hint = document.createElement('div');
  hint.className = 'verso-link-hint';
  hint.textContent = `Document not found: ${path}`;
  const rect = anchor.getBoundingClientRect();
  hint.style.position = 'fixed';
  hint.style.left = `${rect.left}px`;
  hint.style.top = `${rect.bottom + 4}px`;
  hint.style.zIndex = '100';
  document.body.appendChild(hint);
  setTimeout(() => hint.remove(), 3000);
}

/** Resolve a relative path against a base directory path.
 *  Workspace keys are directory paths (e.g., "designs/auth-spec"), not file paths. */
export function resolvePath(base: string, relative: string): string {
  if (!relative || relative === '.') return base;

  const baseParts = base === '.' ? [] : base.split('/');

  const relParts = relative.replace(/\/$/, '').split('/');
  const result = [...baseParts];

  for (const part of relParts) {
    if (part === '..') {
      result.pop();
    } else if (part !== '.') {
      result.push(part);
    }
  }

  return result.length === 0 ? '.' : result.join('/');
}
