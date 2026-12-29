export interface Doc {
  /** Local server: names the document in `/d/<local_id>` URLs. */
  local_id?: string;
  /** Local server: path within the served directory, without `.md`. */
  path?: string;
  content: string;
  head: string | null;
  filename: string;
  title: string;
  read_only?: boolean;
  /** Local server: the author configured on this machine; writes are attributed to it. */
  author?: DocAuthor | null;
}

export interface DocAuthor {
  id: string;
  name: string;
  email: string;
  /** Where the name and email are configured. */
  source: 'document' | 'environment' | 'author_rule' | 'user_config' | 'git';
  /** `source` for people, such as `git config` or the path of a file. */
  source_name: string;
  /** Path of the document's config, where an `[author]` overrides the other sources. */
  document_config: string;
}

export interface Revision {
  rev_id: string;
  parents: string[];
  contributor: string;
  message: string | null;
  created_at: string;
  content_hash: string;
}

export interface RevisionWithContent extends Revision {
  content: string;
  /** The server takes `?rev=` at an asset's address (protocol §5.6). Absent from servers
   *  that don't: they ignore `rev` there and send the latest file, with nothing in the
   *  answer to tell, so only this says that an old revision's own images can be had. */
  assets_by_rev?: boolean;
}

export interface Contributor {
  id: string;
  name: string;
  email: string;
  /** Set when an agent acted for the person that `name` and `email` describe. */
  agent?: string | null;
}

export interface Anchor {
  rev: string;
  start: number;
  end: number;
  exact: string;
  prefix: string;
  suffix: string;
}

/** Set by re-anchoring (spec §15.2). Absent means that hasn't changed anything yet, which
 *  counts as attached. */
export type AnchorState = 'attached' | 'stale' | 'orphaned';

export interface Comment {
  id: string;
  thread_id: string;
  parent_comment_id: string | null;
  contributor: string;
  contributor_name?: string;
  contributor_email?: string;
  body: string;
  created_at: string;
  last_modified: string;
  anchor: Anchor | null;
  anchor_state?: AnchorState;
  status: string;
}

export interface WorkspaceDoc {
  /** Names the document in `/d/<local_id>` URLs. */
  local_id: string;
  /** Path within the served directory, without `.md`. */
  path: string;
  title: string;
  filename: string;
  /** The default document, also served at `/` and by the unprefixed `/api/...` routes. */
  default: boolean;
}

export interface Suggestion {
  id: string;
  contributor: string;
  contributor_name?: string;
  contributor_email?: string;
  created_at: string;
  last_modified: string;
  anchor: Anchor;
  replacement: string;
  status: 'pending' | 'accepted' | 'rejected' | 'not_applicable';
  /** Set by re-anchoring (spec §16.2). Only an attached suggestion can be
   *  accepted; absent means it hasn't been re-anchored and counts as attached. */
  anchor_state?: AnchorState;
  applied_at: string | null;
  applied_in_rev: string | null;
  /** Contributor IDs of who accepted or rejected it, and why it was rejected.
   *  Absent, like null, on records from before these were stored. */
  accepted_by?: string | null;
  rejected_by?: string | null;
  rejection_reason?: string | null;
}

/** A message about the document whose socket it arrives on (see `connectWS`). */
export type WsEvent =
  | { type: 'doc'; content: string; head: string | null }
  | { type: 'comment'; comment: Comment }
  | { type: 'suggestion'; suggestion: Suggestion }
  /** Comments or suggestions changed some other way (a CLI write, a push):
   *  refetch both. */
  | { type: 'review' }
  | { type: 'sync:merged'; head: string; summary: string; lwwCount: number; lwwLoser: string | null; wholeDocument: boolean; assetConflictCount: number; at: string }
  | { type: 'connected' };

export type SyncState = 'disabled' | 'synced' | 'ahead' | 'behind' | 'error' | 'conflict';

export interface SyncStatus {
  enabled: boolean;
  local_head: string | null;
  remote_head: string | null;
  state: SyncState;
  last_synced_at: string | null;
  error: string | null;
}

export type OutlineItem =
  | { type: 'heading'; level: 1 | 2 | 3 | 4; text: string; id: string }
  | { type: 'first-line'; text: string; id: string }
  | { type: 'break' };
