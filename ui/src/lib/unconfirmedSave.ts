// A save whose answer never came: the server may have committed it. Sent again exactly
// as it was, the server recognizes it and names the revision that holds it. Other text
// sent with the same base would be merged with it, as if someone else had written it.
import { canonicalize } from './canon';
import { DiskConflictError, DocumentFullError, HttpError, getDoc, getRevision, getRevisions, postDoc } from './api';
import type { CommitDocResponse, WriteIdentity } from './api';

/** Everything a save sends. */
export interface UnconfirmedSave {
  content: string;
  baseRev: string | null;
  baseContent: string | null;
  message: string;
  identity: WriteIdentity;
  overwriteDisk?: string;
  /** Sent again without an answer, and then not found in the history. */
  wentMissing?: boolean;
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

/** The revision in HEAD's history that `save` made, or null if there is none. */
async function findSaved(save: UnconfirmedSave, docId: string | null): Promise<string | null> {
  const sent = canonicalize(save.content);
  for (const { rev_id, parents } of await getRevisions(docId)) {
    if (parents.length !== 1 || parents[0] !== save.baseRev) continue;
    if ((await getRevision(rev_id, docId)).content === sent) return rev_id;
  }
  return null;
}

/**
 * Send `save` again. Resolves to the revision that holds it and the server's answer, null
 * as for `postDoc`. `rev` is null if the server has no changes to save and neither HEAD nor
 * a revision made from the same base has this text. Resolves to `'not saved'` if it wasn't
 * committed and the server won't take it. Rejects if that is still unknown.
 *
 * `keep` gets the save to send next time, when that differs from `save`.
 */
export async function sendAgain(
  save: UnconfirmedSave,
  docId: string | null,
  keep: (save: UnconfirmedSave) => void,
): Promise<{ rev: string | null; result: CommitDocResponse | null } | 'not saved'> {
  let result: CommitDocResponse | null;
  try {
    result = await sendSave(save, docId);
  } catch (err) {
    // A conflict is reported only for a save that isn't in the history. Any other failure
    // can come before the server looks for it (too large, say, or the author changed), and
    // sending it again could fail forever. So look for it here.
    if (err instanceof DiskConflictError) return 'not saved';
    let rev: string | null;
    try {
      rev = await findSaved(save, docId);
    } catch {
      throw err;
    }
    if (rev !== null) return { rev, result: null };
    // Without an answer from the server itself, it may still be working on the save. Give
    // up on it only the second time, or a save that is always cut off would block all others.
    const refused = err instanceof HttpError && ![502, 503, 504].includes(err.status);
    if (refused || save.wentMissing) return 'not saved';
    keep({ ...save, wentMissing: true });
    throw err;
  }
  if (result) return { rev: savedRevision(result), result };
  // "No changes" doesn't say which revision has the text. If that can't be found out, fail:
  // newer text sent on the old base could be merged with this save.
  return { rev: await findSaved(save, docId) ?? await headHolding(save.content, docId), result };
}

/** The revision holding exactly the text a save sent: what the next save is based on. */
export function savedRevision(result: CommitDocResponse): string {
  return result.client_rev ?? result.merge?.client_rev ?? result.rev_id;
}

/** HEAD, if its text is `content`, else null. */
async function headHolding(content: string, docId: string | null): Promise<string | null> {
  const { content: now, head } = await getDoc(docId);
  return canonicalize(now) === canonicalize(content) ? head : null;
}
