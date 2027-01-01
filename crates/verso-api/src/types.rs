//! The types of `spec/api/verso.graphqls`. Their descriptions are part of what a server
//! serves, so they are the same as there, which a test in verso-cli checks.

use async_graphql::{Enum, SimpleObject, ID};
use serde::Deserialize;

/// The person that this client's writes are attributed to. The name and email can be newer
/// than those in `Document.contributors`.
#[derive(SimpleObject, Debug, Clone, PartialEq, Eq)]
pub struct WriteIdentity {
    /// A `Contributor.id`, though there may be no such contributor in the document yet.
    /// Writes with an `agent` have another one.
    pub contributor_id: ID,
    /// Empty if it isn't known.
    pub name: String,
    /// Empty if it isn't known.
    pub email: String,
}

/// A person, or an agent acting for a person (spec §5).
#[derive(SimpleObject)]
pub(crate) struct Contributor {
    /// The same in every document. The name and email can differ between them.
    pub(crate) id: ID,
    /// The document that this record is from.
    pub(crate) doc_id: ID,
    /// The person's name. Empty if it isn't known.
    pub(crate) name: String,
    /// The person's email address. Empty if it isn't known.
    pub(crate) email: String,
    /// The agent's name, if an agent acted for the person.
    pub(crate) agent: Option<String>,
}

/// A span of the text in one revision, with some of the text around it, so that it can
/// be found again after changes (spec §13). Offsets count Unicode scalar values, not
/// bytes or UTF-16 code units.
#[derive(SimpleObject, Deserialize)]
pub(crate) struct Anchor {
    /// The revision that the offsets are for.
    rev: String,
    /// Where the span starts, from 0.
    start: i32,
    /// Where it ends, exclusive.
    end: i32,
    /// The quoted text. Normally the source text of the span, but whitespace can differ
    /// after the text was edited, as the original quote is then kept (spec §14.9).
    exact: String,
    /// Up to 64 characters before it.
    prefix: String,
    /// Up to 64 characters after it.
    suffix: String,
}

/// How well an anchor fits the current revision (spec §15.2). Only kept up to date for
/// active comments and pending suggestions. For others, it is from when they were
/// closed.
#[derive(Enum, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AnchorState {
    /// The text is there. An anchor that was never re-anchored counts as attached.
    Attached,
    /// The text that was found may not be the same text any more.
    Stale,
    /// The text is gone.
    Orphaned,
}

#[derive(SimpleObject)]
pub(crate) struct Comment {
    /// Unique within the document. A copy of the document has the same IDs.
    pub(crate) id: ID,
    pub(crate) doc_id: ID,
    /// The ID of the thread's first comment. The same as `id` for that one.
    pub(crate) thread_id: ID,
    /// The comment that this one replies to.
    pub(crate) parent_comment_id: Option<ID>,
    /// Null for a record from before this was stored (spec §4.2.1).
    pub(crate) contributor_id: Option<ID>,
    /// Name and email as stored in the comment. Null if only `contributors` has them.
    pub(crate) contributor_name: Option<String>,
    pub(crate) contributor_email: Option<String>,
    pub(crate) body: String,
    pub(crate) created_at: String,
    pub(crate) last_modified: String,
    /// Null for a comment on the whole document, and for a reply.
    pub(crate) anchor: Option<Anchor>,
    /// Null if `anchor` is null. For a reply, look at its thread's first comment. A comment
    /// on the whole document can't lose its place (spec §15.2, §15.3).
    pub(crate) anchor_state: Option<AnchorState>,
    pub(crate) status: CommentStatus,
    pub(crate) resolved_at: Option<String>,
    /// The contributor ID of whoever resolved it.
    pub(crate) resolved_by_id: Option<ID>,
    pub(crate) deleted_at: Option<String>,
}

#[derive(Enum, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CommentStatus {
    Active,
    Resolved,
    Deleted,
}

#[derive(SimpleObject)]
pub(crate) struct Suggestion {
    /// Unique within the document. A copy of the document has the same IDs.
    pub(crate) id: ID,
    pub(crate) doc_id: ID,
    /// Null for a record from before this was stored.
    pub(crate) contributor_id: Option<ID>,
    /// Name and email as stored in the suggestion. Null if only `contributors` has them.
    pub(crate) contributor_name: Option<String>,
    pub(crate) contributor_email: Option<String>,
    pub(crate) created_at: String,
    pub(crate) last_modified: String,
    /// The text to replace.
    pub(crate) anchor: Anchor,
    /// A pending suggestion can only be accepted if it is `ATTACHED`.
    pub(crate) anchor_state: AnchorState,
    /// The text to put there. Empty to delete.
    pub(crate) replacement: String,
    pub(crate) status: SuggestionStatus,
    pub(crate) applied_at: Option<String>,
    /// The revision that applied it.
    pub(crate) applied_in_rev: Option<String>,
    /// The contributor ID of whoever accepted it. Null if not known.
    pub(crate) accepted_by_id: Option<ID>,
    /// The contributor ID of whoever rejected it. Null if not known.
    pub(crate) rejected_by_id: Option<ID>,
    pub(crate) rejection_reason: Option<String>,
}

/// Spec §16.1.
#[derive(Enum, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SuggestionStatus {
    Pending,
    Accepted,
    Rejected,
    /// An overlapping suggestion was accepted.
    NotApplicable,
}

#[derive(SimpleObject, Debug, Clone, PartialEq, Eq)]
pub struct ShareInfo {
    /// Whether the document has a remote.
    pub shared: bool,
    /// The command that shares it, ready to paste into a terminal. Null if it is shared.
    pub command: Option<String>,
}

/// Where a local document stands with its remote.
#[derive(SimpleObject, Debug, Clone, PartialEq, Eq)]
pub struct SyncStatus {
    /// Whether it is synced in the background.
    pub enabled: bool,
    pub state: SyncStatusState,
    /// Null if the document has no revision.
    pub local_head: Option<String>,
    /// The remote's current revision, as last seen.
    pub remote_head: Option<String>,
    pub last_synced_at: Option<String>,
    /// What is wrong, for `BEHIND`, `CONFLICT` and `ERROR`, or why syncing stopped, for
    /// `DISABLED`, if the server can say.
    pub error: Option<String>,
}

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncStatusState {
    /// Not synced in the background.
    Disabled,
    Synced,
    /// There are local revisions to push. Also while both sides have new ones.
    Ahead,
    /// The remote has revisions that aren't here.
    Behind,
    /// The two can't be merged automatically.
    Conflict,
    /// The last sync failed.
    Error,
}
