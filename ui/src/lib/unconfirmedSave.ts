// A save whose answer never came: the server may have committed it. Sent again exactly
// as it was, the server recognizes it and names the revision that holds it. Other text
// sent with the same base would be merged with it, as if someone else had written it.
import { canonicalize } from './canon';
import { AuthorChangedError, DiskConflictError, DocumentFullError, HttpError, getDoc, postDoc } from './api';
import type { CommitDocResponse, WriteIdentity } from './api';

/** Everything a save sends. */
export interface UnconfirmedSave {
  content: string;
  baseRev: string | null;
  baseContent: string | null;
  message: string;
  identity: WriteIdentity;
  overwriteDisk?: string;
}

/** A stored save, or undefined if `v` isn't one. */
export function parseUnconfirmedSave(v: unknown): UnconfirmedSave | undefined {
  if (!v || typeof v !== 'object') return undefined;
  const s = v as Partial<UnconfirmedSave>;
  const textOrNull = (x: unknown) => x === null || typeof x === 'string';
  const ok = typeof s.content === 'string' && textOrNull(s.baseRev) && textOrNull(s.baseContent)
    && typeof s.message === 'string'
    && typeof s.identity?.name === 'string' && typeof s.identity.email === 'string'
    && (s.overwriteDisk === undefined || typeof s.overwriteDisk === 'string');
  return ok ? s as UnconfirmedSave : undefined;
}

export function sendSave(save: UnconfirmedSave, docId: string | null): Promise<CommitDocResponse | null> {
  return postDoc(save.content, save.baseRev, save.identity, save.message, docId, {
    baseContent: save.baseContent, overwriteDisk: save.overwriteDisk,
  });
}

/**
 * Whether a save that failed with `err` may have been committed all the same. A 5xx
 * can come from a proxy, or from a server that failed after it committed.
 */
export function mayHaveSaved(err: unknown): boolean {
  if (!(err instanceof HttpError)) return true;
  return err.status >= 500 && !(err instanceof DocumentFullError);
}

/**
 * Whether `err`, from sending a save again, shows that it was never committed: the
 * server looks for it first, and only then reports these. It refuses a write for its
 * author, its rate or a full document before it looks, so those say nothing.
 */
function showsNotSaved(err: unknown): boolean {
  if (err instanceof DiskConflictError) return true;
  if (!(err instanceof HttpError) || err instanceof AuthorChangedError || err instanceof DocumentFullError) return false;
  // With a reason, a 500 is about this text (an image it shows can't be read, say).
  // Sending it again would fail forever.
  return err.status === 400 || err.status === 409 || (err.status === 500 && err.reason !== null);
}

/**
 * Send `save` again. Resolves as `postDoc` does, or to `'not saved'` if it wasn't
 * committed and can't be. Rejects if that is still unknown.
 */
export async function sendAgain(save: UnconfirmedSave, docId: string | null): Promise<CommitDocResponse | null | 'not saved'> {
  try {
    return await sendSave(save, docId);
  } catch (err) {
    if (showsNotSaved(err)) return 'not saved';
    throw err;
  }
}

/** The revision holding exactly the text a save sent: what the next save is based on. */
export function savedRevision(result: CommitDocResponse): string {
  return result.client_rev ?? result.merge?.client_rev ?? result.rev_id;
}

/** HEAD, if its text is `content`; null if not, or if that can't be found out. */
export async function headHolding(content: string, docId: string | null): Promise<string | null> {
  try {
    const { content: now, head } = await getDoc(docId);
    return canonicalize(now) === canonicalize(content) ? head : null;
  } catch {
    return null;
  }
}
