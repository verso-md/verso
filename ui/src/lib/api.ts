import type { Doc, DocAuthor, Revision, RevisionWithContent, Comment, Contributor, Anchor, Suggestion, SyncStatus, WsEvent, WorkspaceDoc } from './types';
import type { LinkBase } from './markdown';
import { keepSocketOpen } from './liveSocket';
import { addressOfLatest } from './revisionAddress';
import { setDocAuthor, signedOutOf } from './stores';
import type { ContributorIdentity } from './stores';

export class HttpError extends Error {
  /** `reason`: the server's own explanation, when its response gave one. */
  constructor(public readonly status: number, message: string, public readonly reason: string | null = null) {
    super(message);
    this.name = 'HttpError';
  }
}

/** The server answered a request with something other than JSON, such as an
 *  HTML page. A server from another version does this for an API route it
 *  doesn't have. */
export class UnreadableReplyError extends Error {
  constructor(url: string) {
    super(`The reply from ${url} isn't JSON`);
    this.name = 'UnreadableReplyError';
  }
}

/** The JSON body of a successful response, or an `UnreadableReplyError`. */
export async function readJson<T>(res: Response): Promise<T> {
  // Outside the `try`: this rejects when the connection drops mid-reply.
  const text = await res.text();
  try {
    return JSON.parse(text) as T;
  } catch {
    throw new UnreadableReplyError(res.url);
  }
}

/** A write carrying `from_rev` was refused because HEAD has moved on: the
 *  offsets in the request were computed against a revision that is no longer
 *  current, so storing them would anchor to the wrong text. */
export class StaleRevisionError extends HttpError {
  constructor(public readonly head: string | null) {
    super(409, 'stale revision', 'stale_revision');
    this.name = 'StaleRevisionError';
  }
}

/** Throws StaleRevisionError for a 409 `stale_revision` response. */
async function throwIfStaleRevision(res: Response): Promise<void> {
  if (res.status !== 409) return;
  const body = await res.clone().json().catch(() => null);
  if (body?.error === 'stale_revision') throw new StaleRevisionError(body.head ?? null);
}

/** The server refused a suggestion because its text has an uncommitted copy (409 with
 *  code `UNCOMMITTED_COPY`). `message` is the server's text, which says to commit
 *  first. Resending can succeed after that, with an anchor on the new revision. */
export class UncommittedCopyError extends HttpError {
  constructor(message: string) {
    super(409, message, message);
    this.name = 'UncommittedCopyError';
  }
}

/** Throw `UncommittedCopyError` if `res` is that refusal. */
async function throwIfUncommittedCopy(res: Response): Promise<void> {
  if (res.status !== 409) return;
  const body = await res.clone().json().catch(() => null) as { error?: string; code?: string } | null;
  if (body?.code === 'UNCOMMITTED_COPY' && body.error) throw new UncommittedCopyError(body.error);
}

/** The server refused a write because the document is over its storage caps
 *  (413 with code `DOCUMENT_FULL`). `message` is the server's text, which
 *  says the document is read-only and how to export it. */
export class DocumentFullError extends HttpError {
  constructor(message: string, status = 413) {
    super(status, message);
    this.name = 'DocumentFullError';
  }
}

/** The server refused a write because it is out of storage as a whole
 *  (507 with code `STORAGE_FULL`). A `DocumentFullError` so every caller
 *  that shows the server's message for a full document does the same here:
 *  retrying won't help until the operator frees space. */
export class StorageFullError extends DocumentFullError {
  constructor(message: string) {
    super(message, 507);
    this.name = 'StorageFullError';
  }
}

/** The server refused a write because this address made too many recently
 *  (429 with code `RATE_LIMITED`). `message` is the server's text, which says
 *  when to try again. */
export class RateLimitedError extends HttpError {
  constructor(message: string) {
    super(429, message);
    this.name = 'RateLimitedError';
  }
}

/** The local server refused a write because the author configured by now isn't
 *  the one the page showed (409 with code `AUTHOR_CHANGED`). Nothing was
 *  recorded, and the page shows the new one, so resending can succeed. */
export class AuthorChangedError extends HttpError {
  constructor(public readonly author: DocAuthor) {
    const who = `${author.name.trim() || author.email} <${author.email}>, from ${author.source_name}`;
    const message = `The author is now ${who}. Nothing was recorded. Try again to go on as that author.`;
    super(409, message, message);
    this.name = 'AuthorChangedError';
  }
}

/** Throw `DocumentFullError`, `StorageFullError` or `RateLimitedError` if
 *  `res` is one of those rejections from the server. */
async function throwIfDocumentFull(res: Response): Promise<void> {
  if (res.status !== 413 && res.status !== 429 && res.status !== 507) return;
  const body = await res.clone().json().catch(() => ({})) as { error?: string; code?: string };
  if (!body.error) return;
  if (res.status === 413 && body.code === 'DOCUMENT_FULL') throw new DocumentFullError(body.error);
  if (res.status === 429 && body.code === 'RATE_LIMITED') throw new RateLimitedError(body.error);
  if (res.status === 507 && body.code === 'STORAGE_FULL') throw new StorageFullError(body.error);
}

/** A rejection whose `message` says all there is to say. */
export function explainsItself(e: unknown): e is DocumentFullError | RateLimitedError | AuthorChangedError {
  return e instanceof DocumentFullError || e instanceof RateLimitedError || e instanceof AuthorChangedError;
}

/** The message of a rejection that explains itself, else `fallback`. */
export function writeErrorMessage(e: unknown, fallback: string): string {
  return explainsItself(e) ? e.message : fallback;
}

// BASE must be a relative path prefix (e.g. '' or '/d/abc123'), not an absolute URL.
const RAW_BASE = (window.__VERSO_API__ || '').replace(/\/+$/, '');
if (RAW_BASE.includes('://')) {
  throw new Error(
    "window.__VERSO_API__ must be a relative path prefix (e.g. '' or '/d/abc123'), not an absolute URL."
  );
}
if (RAW_BASE !== '' && (!RAW_BASE.startsWith('/') || RAW_BASE.includes('?') || RAW_BASE.includes('#'))) {
  throw new Error(
    "window.__VERSO_API__ must be '' or a slash-prefixed relative path prefix without '?' or '#' (e.g. '/d/abc123')."
  );
}
export const BASE = RAW_BASE;

/**
 * `fetch`, also tracking whether the local server still accepts this browser:
 * the daemon and `verso serve --auth` answer 401 without a valid session.
 */
export async function apiFetch(...args: Parameters<typeof fetch>): Promise<Response> {
  const res = await fetch(...args);
  if (BASE) return res; // Hosted: no sessions.
  if (res.status === 401) {
    const body = await res.clone().json().catch(() => null) as { kind?: string } | null;
    signedOutOf.set(body?.kind === 'serve' ? 'serve' : 'daemon');
  } else if (res.ok) {
    signedOutOf.set(null);
  }
  return res;
}

/** Whether the page is served by the local daemon, which needs a token. */
export async function isServedByDaemon(): Promise<boolean> {
  if (BASE) return false;
  try {
    const res = await fetch('/health');
    return ((await res.json()) as { kind?: string }).kind === 'daemon';
  } catch {
    return false;
  }
}

/**
 * URL prefix of a document: `/d/<docId>` for one opened by its local ID on
 * `verso serve`, else BASE (the hosted document, or the local server's default
 * one). Its API is under `/api` there, and its relative links resolve
 * against it.
 *
 * Every call below that takes a `docId` acts on that document.
 */
export function docBase(docId?: string | null): string {
  return docId ? `/d/${encodeURIComponent(docId)}` : BASE;
}

/** What the open document's relative images and links resolve against. */
export function linkBase(docId: string | null, doc: Doc | null): LinkBase {
  return docId ? { prefix: docBase(docId), path: doc?.path ?? '' } : BASE;
}

/**
 * What a revision's own images resolve against. As `linkBase`, but the document's own
 * address also where the page is at the local server's root: only `/assets/` is served
 * there, and a document can have its images in other directories.
 */
export function revisionImageBase(docId: string | null, doc: Doc | null): LinkBase {
  return linkBase(docId ?? (BASE ? null : doc?.local_id ?? null), doc);
}

/** Who a write is from; `configured` marks the author the local server found. */
export type WriteIdentity = ContributorIdentity & { configured?: boolean; id?: string };

/**
 * Identity fields for a write's JSON body. In the body rather than in
 * `X-Contributor-*` headers, because fetch throws on a header value outside
 * Latin-1 (e.g. the name 李雷). Also sent for the author the server configured
 * (`configured: true`): the server uses the configured author if there still is
 * one, but that can have been removed since the page got it. The write is then by
 * the author the page shows, not `anonymous`.
 */
export function identityFields(identity?: WriteIdentity): { author_name?: string; author_email?: string } {
  if (!identity) return {};
  return { author_name: identity.name, author_email: identity.email };
}

/**
 * Send a write by `identity`. The local server is told which configured author the
 * page shows, and refuses the write if another is configured by now: git config or
 * a config file can have changed since. Throws `AuthorChangedError` then.
 */
async function sendWrite(
  path: string,
  init: Pick<RequestInit, 'body' | 'signal' | 'keepalive'>,
  identity: WriteIdentity | undefined,
  docId: string | null | undefined,
): Promise<Response> {
  const headers: Record<string, string> = { 'Content-Type': 'application/json' };
  if (!BASE) headers['X-Verso-Shown-Author'] = (identity?.configured && identity.id) || 'none';
  const res = await apiFetch(path, { method: 'POST', headers, ...init });
  if (res.status === 409) {
    const body = await res.clone().json().catch(() => null) as { code?: string; author?: DocAuthor } | null;
    if (body?.code === 'AUTHOR_CHANGED' && body.author) {
      setDocAuthor(docId ?? null, body.author);
      throw new AuthorChangedError(body.author);
    }
  }
  return res;
}

export async function getDoc(docId?: string | null, signal?: AbortSignal): Promise<Doc> {
  const path = `${docBase(docId)}/api/doc`;
  const res = await (signal ? apiFetch(path, { signal }) : apiFetch(path));
  if (!res.ok) throw new HttpError(res.status, `GET ${path} failed: ${res.status}`);
  return readJson(res);
}

export async function getRevisions(docId?: string | null): Promise<Revision[]> {
  const path = `${docBase(docId)}/api/revisions`;
  const res = await apiFetch(path);
  if (!res.ok) throw new Error(`GET ${path} failed: ${res.status}`);
  return readJson(res);
}

/** Fetch one revision with its content. */
export async function getRevision(id: string, docId?: string | null, signal?: AbortSignal): Promise<RevisionWithContent> {
  const path = `${docBase(docId)}/api/revisions/${encodeURIComponent(id)}`;
  const res = await (signal ? apiFetch(path, { signal }) : apiFetch(path));
  if (!res.ok) {
    const body = await res.json().catch(() => null) as { error?: unknown } | null;
    const reason = typeof body?.error === 'string' && body.error ? body.error : null;
    throw new HttpError(res.status, `GET ${path} failed: ${res.status}`, reason);
  }
  return readJson(res);
}

export async function getContributors(docId?: string | null): Promise<Contributor[]> {
  const path = `${docBase(docId)}/api/contributors`;
  const res = await apiFetch(path);
  if (!res.ok) throw new Error(`GET ${path} failed: ${res.status}`);
  return readJson(res);
}

export async function getComments(docId?: string | null): Promise<Comment[]> {
  const path = `${docBase(docId)}/api/comments`;
  const res = await apiFetch(path);
  if (!res.ok) throw new Error(`GET ${path} failed: ${res.status}`);
  return readJson(res);
}

/** Set when the save's base revision was no longer HEAD and the server merged it. */
export interface SaveMerge {
  merged: true;
  /** The revision holding exactly the content that was saved. */
  client_rev: string;
  /** Overlapping hunks resolved last-writer-wins. */
  lww: number;
  /** Revision whose text last-writer-wins discarded, if any. */
  lww_loser: string | null;
  /** Too many lines changed to combine the two sides, so one side's whole
   *  document was kept. Absent from servers that predate it. */
  whole_document?: boolean;
}

export interface CommitDocResponse {
  /** New HEAD: the merge revision when `merge` is set. */
  rev_id: string;
  content_hash: string;
  /** HEAD content after the commit. */
  content: string;
  merge: SaveMerge | null;
  /** Local server: changes made to the file on disk since the editor loaded
   *  it were merged into the save. Absent from the hosted server. */
  disk_merged?: boolean;
  /** The revision holding exactly the text sent, when it isn't `rev_id` (a
   *  merge, or a retry of a save already applied). The next save's base. */
  client_rev?: string | null;
}

/**
 * The local server refused a save because the file changed on disk since the
 * editor loaded it, in a way that overlaps the save (409 with code
 * `WORKING_COPY_CONFLICT`). Carries what is on disk now.
 */
/** Why a save was refused over a change on disk (see DiskConflictError). */
export type DiskConflictReason = 'overlap' | 'whole_document' | 'uncommitted' | 'changing';

export class DiskConflictError extends HttpError {
  /** `overlap`: the disk edit and the save change the same place.
   *  `whole_document`: too many lines changed to merge the disk edit and the save.
   *  `uncommitted`: a revision was saved since the editor loaded, and the file
   *  also holds uncommitted text, so it can't be merged automatically.
   *  `changing`: the file kept changing while the save ran. */
  constructor(
    public readonly content: string,
    public readonly head: string,
    public readonly reason: DiskConflictReason = 'overlap',
  ) {
    super(409, 'the file changed on disk and conflicts with your edits');
    this.name = 'DiskConflictError';
  }
}

/**
 * Commit the full document. `baseRev` is the revision `content` was loaded
 * from; if HEAD has moved since, the server merges instead of overwriting.
 * `check.baseContent` is the text the edit started from: the local server
 * merges in changes made to the file on disk since, or throws
 * DiskConflictError if they overlap. `check.overwriteDisk` is the file
 * content such a conflict reported, when the user chose to save over it. A blank `message` is omitted, and the server records `edit`.
 */
export async function postDoc(
  content: string,
  baseRev: string | null,
  identity?: WriteIdentity,
  message?: string,
  docId?: string | null,
  check?: { baseContent?: string | null; overwriteDisk?: string },
): Promise<CommitDocResponse | null> {
  const path = `${docBase(docId)}/api/doc`;
  const res = await sendWrite(path, {
    body: JSON.stringify({
      content,
      ...(baseRev ? { base_rev: baseRev } : {}),
      ...(check?.baseContent != null ? { base_content: check.baseContent } : {}),
      ...(check?.overwriteDisk != null ? { overwrite_disk: check.overwriteDisk } : {}),
      ...(message?.trim() ? { message: message.trim() } : {}),
      ...identityFields(identity),
    }),
  }, identity, docId);
  await throwIfDocumentFull(res);
  if (res.status === 400) {
    const body = await res.json().catch(() => ({})) as { error?: string };
    if (body.error === 'no changes') return null;
    throw new HttpError(400, body.error || `POST ${path} failed: 400`, body.error || null);
  }
  if (res.status === 409) {
    const body = await res.json().catch(() => ({})) as { code?: string; content?: string; head?: string; reason?: string };
    if (body.code === 'WORKING_COPY_CONFLICT' && typeof body.content === 'string' && typeof body.head === 'string') {
      const reason = body.reason === 'whole_document' || body.reason === 'uncommitted' || body.reason === 'changing' ? body.reason : 'overlap';
      throw new DiskConflictError(body.content, body.head, reason);
    }
    throw new HttpError(409, 'merge conflict');
  }
  if (!res.ok) {
    // Show the server's reason (e.g. an invalid `assets_dirs` entry or an
    // unreadable image) rather than a bare status code.
    const body = await res.json().catch(() => ({})) as { error?: string };
    throw new HttpError(res.status, body.error || `POST ${path} failed: ${res.status}`, body.error || null);
  }
  return readJson(res);
}

/** Replace the text at `anchor` with `replacement`. */
export interface DocEdit {
  anchor: Anchor;
  replacement: string;
}

export interface DocEditsResult {
  /** The new HEAD, or null when nothing was committed. */
  rev_id: string | null;
  /** The document's text now, or null when the server didn't say (no changes). */
  content: string | null;
  /** Edits whose text was changed or deleted since, by index in the request. */
  rejected: { index: number; reason: string }[];
}

/** `fetch` refuses a `keepalive` request once the bodies of those in flight would
 *  exceed 64 KiB, all of them together. Past that a request goes without it, and
 *  closing the page can cancel it. An edit takes about 250 bytes, so that takes some
 *  200 ticks unsaved as the page closes (they are sent once it is hidden). */
const KEEPALIVE_MAX_BYTES = 60_000;
let keepaliveBytes = 0;
const EDITS_TIMEOUT_MS = 30_000;

/**
 * Commit targeted edits on top of whatever HEAD is now, leaving the rest of the
 * document alone. `baseRev` is the revision the anchors were built against. The request
 * outlives the page (if it isn't too large), so it can be sent as the reader leaves.
 */
export async function postDocEdits(
  baseRev: string,
  edits: DocEdit[],
  message: string,
  identity?: WriteIdentity,
  docId?: string | null,
): Promise<DocEditsResult> {
  const path = `${docBase(docId)}/api/doc/edits`;
  const body = JSON.stringify({ base_rev: baseRev, message, edits, ...identityFields(identity) });
  const bytes = new TextEncoder().encode(body).length;
  const keepalive = keepaliveBytes + bytes <= KEEPALIVE_MAX_BYTES;
  if (keepalive) keepaliveBytes += bytes;
  let res: Response;
  try {
    res = await sendWrite(path, {
      body,
      keepalive,
      signal: AbortSignal.timeout(EDITS_TIMEOUT_MS),
    }, identity, docId);
  } finally {
    if (keepalive) keepaliveBytes -= bytes;
  }
  await throwIfDocumentFull(res);
  if (res.ok) return readJson(res);
  const answer = await res.json().catch(() => ({})) as { error?: string; content?: string; rejected?: DocEditsResult['rejected'] };
  if (res.status === 400 && answer.error === 'no changes') return { rev_id: null, content: null, rejected: [] };
  // None of the edits could be applied.
  if (res.status === 409 && Array.isArray(answer.rejected)) {
    return { rev_id: null, content: answer.content ?? null, rejected: answer.rejected };
  }
  throw new HttpError(res.status, answer.error || `POST ${path} failed: ${res.status}`, answer.error || null);
}

/** Thrown by postPush when the document has never been shared (no remotes
 *  configured). Not a failure — the UI explains how to share instead. A
 *  missing `origin` alongside other remotes is still a plain Error. */
export class NoRemoteError extends Error {
  /** Runnable `verso share <file>` command for this document, from the server. */
  constructor(message: string, public readonly command: string | null = null) {
    super(message);
    this.name = 'NoRemoteError';
  }
}

/** Whether a local document has a remote for Share to push to. */
export interface ShareInfo {
  shared: boolean;
  /** Runnable `verso share <file>` command, when it has no remote. */
  command?: string;
}

/** Ask the local server whether the document has a remote. Null when the
 *  answer isn't available (an older server, say): the push then reports. */
export async function getShareInfo(docId?: string | null): Promise<ShareInfo | null> {
  const path = `${docBase(docId)}/api/share`;
  try {
    const res = await apiFetch(path);
    if (!res.ok) return null;
    const body = (await res.json()) as Partial<ShareInfo>;
    return typeof body.shared === 'boolean' ? (body as ShareInfo) : null;
  } catch {
    return null;
  }
}

/** Push the document to its remote.
 *  A document with no remote throws NoRemoteError without attempting the push. */
export async function postPush(docId?: string | null): Promise<{ url: string }> {
  // On the remote server (BASE is non-empty) we're already at the share URL —
  // return the current page URL without making a network request. Sharing
  // means the latest revision, whichever is shown.
  if (BASE) return { url: addressOfLatest() };
  // Check first, so an unshared document doesn't send a push that fails
  // (and logs a console error) every time Share is opened.
  const info = await getShareInfo(docId);
  if (info && !info.shared) {
    throw new NoRemoteError('this document has no remote', info.command || null);
  }
  const path = `${docBase(docId)}/api/push`;
  const res = await apiFetch(path, { method: 'POST' });
  if (!res.ok) {
    const body = (await res.json().catch(() => ({}))) as { error?: string; code?: string; command?: string };
    if (body.code === 'no_remote') {
      throw new NoRemoteError(
        body.error || 'this document has no remote',
        typeof body.command === 'string' && body.command ? body.command : null,
      );
    }
    throw new Error(body.error || `POST ${path} failed: ${res.status}`);
  }
  return readJson(res);
}

export interface PostItemOptions {
  /** Client-chosen creation time; reuse it on retries of the same draft so the
   *  server dedupes them (see lib/draftSubmit.ts). */
  createdAt?: string;
  signal?: AbortSignal;
  /** Revision the anchor's offsets were computed against. The server refuses
   *  the write (409) if HEAD has moved, rather than anchoring those offsets
   *  to different text. */
  fromRev?: string;
  /** Document to write to, by local ID (see `docBase`). */
  docId?: string | null;
}

export async function postComment(
  body: string,
  anchor?: Anchor,
  threadId?: string,
  parentCommentId?: string,
  identity?: WriteIdentity,
  opts: PostItemOptions = {},
): Promise<Comment> {
  const path = `${docBase(opts.docId)}/api/comments`;
  const res = await sendWrite(path, {
    body: JSON.stringify({
      body,
      anchor,
      thread_id: threadId,
      parent_comment_id: parentCommentId,
      from_rev: opts.fromRev,
      created_at: opts.createdAt,
      ...identityFields(identity),
    }),
    signal: opts.signal,
  }, identity, opts.docId);
  await throwIfStaleRevision(res);
  await throwIfDocumentFull(res);
  if (!res.ok) throw new HttpError(res.status, `POST ${path} failed: ${res.status}`);
  return readJson(res);
}

// ---------------------------------------------------------------------------
// Suggestions API
// ---------------------------------------------------------------------------

export async function getSyncStatus(docId?: string | null): Promise<SyncStatus> {
  const path = `${docBase(docId)}/api/sync-status`;
  const res = await apiFetch(path);
  if (!res.ok) throw new Error(`GET ${path} failed: ${res.status}`);
  return readJson(res);
}

export async function getSuggestions(docId?: string | null): Promise<Suggestion[]> {
  const path = `${docBase(docId)}/api/suggestions`;
  const res = await apiFetch(path);
  if (!res.ok) throw new Error(`GET ${path} failed: ${res.status}`);
  return readJson(res);
}

export async function postSuggestion(
  replacement: string,
  anchor: Anchor,
  identity?: WriteIdentity,
  opts: PostItemOptions = {},
  docId?: string | null,
): Promise<Suggestion> {
  const path = `${docBase(docId)}/api/suggestions`;
  const res = await sendWrite(path, {
    body: JSON.stringify({
      replacement,
      anchor,
      from_rev: opts.fromRev,
      created_at: opts.createdAt,
      ...identityFields(identity),
    }),
    signal: opts.signal,
  }, identity, docId);
  await throwIfStaleRevision(res);
  await throwIfUncommittedCopy(res);
  await throwIfDocumentFull(res);
  if (!res.ok) throw new HttpError(res.status, `POST ${path} failed: ${res.status}`);
  return readJson(res);
}

/** Path of the accept/reject route for suggestion `id`. */
function suggestionActionPath(id: string, action: 'accept' | 'reject', docId?: string | null): string {
  return `${docBase(docId)}/api/suggestions/${encodeURIComponent(id)}/${action}`;
}

export async function acceptSuggestion(
  id: string,
  docId?: string | null,
  identity?: WriteIdentity,
): Promise<Suggestion> {
  const path = suggestionActionPath(id, 'accept', docId);
  const res = await sendWrite(path, {
    body: JSON.stringify(identityFields(identity)),
  }, identity, docId);
  await throwIfDocumentFull(res);
  if (!res.ok) throw await suggestionActionError(res, path);
  return readJson(res);
}

/** An `HttpError` for a refused accept or reject, carrying the server's
 *  `error` text (e.g. why a suggestion can't be applied) as `reason`. */
async function suggestionActionError(res: Response, path: string): Promise<HttpError> {
  const body = await res.json().catch(() => ({})) as { error?: unknown };
  const reason = typeof body.error === 'string' && body.error ? body.error : null;
  return new HttpError(res.status, `POST ${path} failed: ${res.status}`, reason);
}

export async function rejectSuggestion(
  id: string,
  docId?: string | null,
  identity?: WriteIdentity,
): Promise<Suggestion> {
  const path = suggestionActionPath(id, 'reject', docId);
  const res = await sendWrite(path, {
    body: JSON.stringify(identityFields(identity)),
  }, identity, docId);
  await throwIfDocumentFull(res);
  if (!res.ok) throw await suggestionActionError(res, path);
  return readJson(res);
}

export async function resolveComment(id: string, identity?: WriteIdentity, docId?: string | null): Promise<Comment> {
  const path = `${docBase(docId)}/api/comments/${encodeURIComponent(id)}/resolve`;
  const res = await sendWrite(path, {
    body: JSON.stringify(identityFields(identity)),
  }, identity, docId);
  await throwIfDocumentFull(res);
  if (!res.ok) throw new Error(`POST ${path} failed: ${res.status}`);
  return readJson(res);
}

// ---------------------------------------------------------------------------
// Workspace API
// ---------------------------------------------------------------------------

export async function getWorkspaceDocs(): Promise<WorkspaceDoc[]> {
  const res = await apiFetch(`${BASE}/api/workspace`);
  if (!res.ok) throw new Error(`GET /api/workspace failed: ${res.status}`);
  return readJson(res);
}

/** Listen for changes to one document. Returns a function that disconnects. */
export function connectWS(
  onEvent: (event: WsEvent) => void,
  onReconnect?: () => void,
  docId?: string | null,
): () => void {
  return keepSocketOpen({
    path: `${docBase(docId)}/api/ws`,
    onOpen: (_socket, mayHaveMissed) => {
      if (mayHaveMissed) onReconnect?.();
    },
    onMessage: data => onEvent(data as WsEvent),
    // A refused WebSocket doesn't say why. If it was for want of a session,
    // this request is refused too, and `apiFetch` notes it.
    onDown: () => { if (!BASE) getSyncStatus(docId).catch(() => {}); },
  });
}
