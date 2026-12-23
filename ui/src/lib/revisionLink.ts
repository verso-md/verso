// Fetching the revision that a link names (see revisionAddress.ts for the link itself).
import { BASE, getRevision, HttpError, UnreadableReplyError } from './api';
import type { Revision, RevisionWithContent } from './types';

/** Why the revision a link names can't be shown. */
export type RevisionLinkProblem = 'invalid' | 'several' | 'ambiguous' | 'unknown' | 'refused' | 'failed';

export class RevisionLinkError extends Error {
  /** `reason`: the server's own explanation, if it gave one. */
  constructor(public readonly problem: RevisionLinkProblem, public readonly reason: string | null = null) {
    super(`The linked revision can't be shown: ${problem}`);
    this.name = 'RevisionLinkError';
  }
}

/**
 * Fetch the one revision that `asked`, the values of `rev`, names. Throws a
 * `RevisionLinkError` if there is none to show. `list` is the document's revisions.
 */
export async function fetchLinkedRevision(
  asked: string[],
  docId: string | null,
  list: Promise<Revision[]>,
): Promise<RevisionWithContent> {
  if (asked.length !== 1) throw new RevisionLinkError('several');
  const [id] = asked;
  if (!/^[0-9a-f]{8,64}$/.test(id)) throw new RevisionLinkError('invalid');
  const matches = id.length === 64 ? [] : (await list).filter(r => r.rev_id.startsWith(id));
  if (matches.length > 1) throw new RevisionLinkError('ambiguous');
  let revision: RevisionWithContent;
  try {
    // By the prefix first: the server may have a second match outside the list, which
    // holds only HEAD's history.
    revision = await getRevision(id, docId).catch(e => {
      const unread = e instanceof HttpError && (e.status === 400 || e.status === 404) && !saysAmbiguous(e);
      // A server that takes only full IDs. It takes only fast-forward pushes, so its
      // revisions are normally all in HEAD's history, and one match there is the one.
      if (unread && matches.length === 1) return getRevision(matches[0].rev_id, docId);
      throw e;
    });
  } catch (e) {
    throw linkError(e);
  }
  if (!revision.rev_id.startsWith(id)) {
    throw new RevisionLinkError('failed', 'It answered with another revision.');
  }
  return revision;
}

/** The local server answers 400 for an ambiguous prefix, and says so only in words. */
function saysAmbiguous(e: HttpError): boolean {
  return e.status === 400 && /ambiguous/i.test(e.reason ?? '');
}

function linkError(e: unknown): unknown {
  if (e instanceof UnreadableReplyError) return new RevisionLinkError('failed', "Its reply can't be read.");
  if (!(e instanceof HttpError)) return new RevisionLinkError('failed', 'The connection was lost.');
  // On a local server, a 401 is about this browser's session, not the revision.
  if (e.status === 401 && !BASE) return e;
  if (saysAmbiguous(e)) return new RevisionLinkError('ambiguous');
  if (e.status === 404 || e.status === 410) return new RevisionLinkError('unknown');
  if (e.status === 401 || e.status === 403 || e.status === 451) return new RevisionLinkError('refused', e.reason);
  // Also a 400: the ID was checked before asking, so the link isn't what's wrong.
  return new RevisionLinkError('failed', e.reason);
}
