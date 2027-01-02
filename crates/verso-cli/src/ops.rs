//! What the new, read, comment, suggest, apply, commit, status and log commands do, as
//! functions that return data. Nothing here prints or exits: results, and anything the
//! user should be told along the way ([`Notice`]), go back to the caller. That
//! lets callers without a terminal use them, such as an MCP server, whose
//! stdout carries its protocol.
//!
//! Open a document with [`open`]. Each operation (a function returning
//! [`OpResult`]) takes the store lock itself; callers of the other functions
//! that write must hold it.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, OnceCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use unicode_normalization::{char::decompose_canonical, UnicodeNormalization};

use crate::index;
use crate::terminal::printable;
use crate::time::now_iso8601;
use verso_core::anchor::build_anchor;
use verso_core::annotations::{parse_instant, to_storage_json};
use verso_core::assets::{references, without_dot_segments, Scope};
use verso_core::blocks::{self, Block, TokenError};
use verso_core::canon;
use verso_core::edit::{accept_span, moved_span, occurrences, usv_range_to_bytes, MAX_EDITS};
use verso_core::follow::follow;
use verso_core::identity::contributor_for;
use verso_core::objects::{
    self, compute_suggestion_id, Anchor, Comment, Contributor, Revision, Suggestion,
};
use verso_core::reanchor::{self, AnchoredText, UnsureAnchor};
use verso_core::store::{Store, WorkingCopyChanged};

// ---------------------------------------------------------------------------
// Results, notices and errors
// ---------------------------------------------------------------------------

/// What an operation returned, and what to tell the user about it.
#[derive(Debug, Serialize)]
pub(crate) struct Outcome<T> {
    pub(crate) value: T,
    pub(crate) notices: Vec<Notice>,
}

pub(crate) type OpResult<T> = std::result::Result<Outcome<T>, Error>;

/// Something the user should know that isn't a failure. `message` has no
/// "note:" or "warning:" in front.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Notice {
    pub(crate) kind: NoticeKind,
    pub(crate) message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NoticeKind {
    /// An identity from git config was saved to the document. This is given
    /// once per document, so always show it.
    Identity,
    /// The document's saved author isn't the one the user would otherwise be.
    /// Goes to [`AUTHOR_WARNING_SINK`] too.
    Author,
    /// The global document index could not be updated, or its database can't
    /// work as it should here.
    Index,
    /// Part of the history could not be read.
    History,
    /// An asset is missing, or isn't tracked.
    Asset,
    /// Anchors became stale or orphaned.
    Anchor,
    /// The anchor of a comment or suggestion is malformed.
    MalformedAnchor,
    /// The text read has uncommitted changes.
    Uncommitted,
    /// An operation failed, and something it made could not be removed.
    Leftover,
}

/// Shows a [`NoticeKind::Author`] at once, before the write it is about: what
/// is recorded can't be given another author later. Set by the CLI, which then
/// leaves these out when it shows the notices of the operation.
pub(crate) static AUTHOR_WARNING_SINK: std::sync::OnceLock<fn(&Notice)> =
    std::sync::OnceLock::new();

impl Notice {
    pub(crate) fn new(kind: NoticeKind, message: impl Into<String>) -> Self {
        let message = message.into();
        Notice { kind, message }
    }
}

/// Why an operation failed.
#[derive(Debug)]
pub(crate) struct Error {
    /// For `verso mcp`. The CLI only shows the message.
    pub(crate) kind: ErrorKind,
    /// Notices from before the failure. Still to be shown: what they report
    /// has happened.
    pub(crate) notices: Vec<Notice>,
    /// Where a comment or suggestion could go instead, if its target wasn't
    /// found or is ambiguous. The message lists these too.
    pub(crate) candidates: Vec<Candidate>,
    /// The edits that [`apply_edits`] couldn't apply. The message lists these too.
    pub(crate) failed_edits: Vec<FailedEdit>,
    /// The message and its causes.
    pub(crate) cause: anyhow::Error,
}

/// A place in the text of `HEAD`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Candidate {
    /// The token of the block it is in or, if it spans several, starts in.
    /// `None` outside of any block, such as in a link reference definition.
    pub(crate) token: Option<String>,
    /// For one of several matches of a quote, the `occurrence` that picks it. The
    /// token doesn't: it is for the whole block.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) occurrence: Option<usize>,
    /// The line it starts on (1-based).
    pub(crate) line: usize,
    /// The text of the block. For one of several matches of a quote, the match
    /// in brackets, with some of the line around it.
    pub(crate) text: String,
}

impl Candidate {
    fn block(block: &Block, content: &str) -> Self {
        Candidate {
            token: Some(block.token.clone()),
            occurrence: None,
            line: block.start_line,
            text: block.text(content).to_string(),
        }
    }
}

/// The failures a caller may want to handle differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ErrorKind {
    /// The path isn't a verso document.
    NotADocument,
    /// The document or the file to create is already there.
    AlreadyExists,
    /// The working copy has uncommitted changes, so text can't be anchored.
    DirtyWorkingCopy,
    /// Another program changed the working copy meanwhile. Trying again may work.
    WorkingCopyChanged,
    /// Another process held the store lock for too long. Trying again may work.
    Busy,
    /// No comment or suggestion has this ID, or the text isn't there.
    NoMatch,
    /// The ID prefix or the text matches more than once.
    Ambiguous,
    /// The comment is already resolved or deleted.
    NotActive,
    /// The suggestion was already accepted, rejected or superseded.
    NotPending,
    /// The text a suggestion replaces has changed, or its anchor is for
    /// another revision.
    StaleAnchor,
    /// The text a suggestion replaces can't be located any more.
    OrphanedAnchor,
    /// No author identity is configured.
    NoAuthor,
    /// HEAD is no longer the revision the caller expected.
    HeadMoved,
    /// Some edits of a batch can't be applied, so none were.
    EditsFailed,
    /// The edit replaces some of the same text as another one in its batch.
    Overlap,
    /// An argument is malformed or out of range.
    InvalidInput,
    /// Anything else, such as an I/O error.
    Other,
}

/// A failure of a known kind, in the `anyhow` errors used within this module.
#[derive(Debug)]
struct Failure {
    kind: ErrorKind,
    message: String,
    candidates: Vec<Candidate>,
    edits: Vec<FailedEdit>,
}

impl Failure {
    fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        let message = message.into();
        Failure {
            kind,
            message,
            candidates: Vec::new(),
            edits: Vec::new(),
        }
    }

    /// A failure to find one block, listing `candidates` after `message`.
    fn with_blocks(kind: ErrorKind, mut message: String, candidates: Vec<Candidate>) -> Self {
        for Candidate {
            token, line, text, ..
        } in &candidates
        {
            let token = token.as_deref().unwrap_or_default();
            let text = escape_for_display(text, 100);
            message.push_str(&format!("\n  [{token}] line {line}: {text}"));
        }
        Failure {
            candidates,
            ..Failure::new(kind, message)
        }
    }

    /// A batch of `total` edits, of which `edits` can't be applied.
    fn with_edits(edits: Vec<FailedEdit>, total: usize) -> Self {
        let mut message = format!(
            "{} of {total} edits can't be applied, so nothing was changed:",
            edits.len()
        );
        for edit in &edits {
            let reason = edit.message.replace('\n', "\n  ");
            message.push_str(&format!("\n  edits[{}]: {reason}", edit.index));
        }
        Failure {
            edits,
            ..Failure::new(ErrorKind::EditsFailed, message)
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

/// `bail!` with an [`ErrorKind`].
macro_rules! fail {
    ($kind:ident, $($message:tt)*) => {
        return Err(Failure::new(ErrorKind::$kind, format!($($message)*)).into())
    };
}

/// Run an operation, collecting its notices whether or not it succeeds.
fn run<T>(op: impl FnOnce(&mut Vec<Notice>) -> Result<T>) -> OpResult<T> {
    let mut notices = Vec::new();
    match op(&mut notices) {
        Ok(value) => Ok(Outcome { value, notices }),
        Err(cause) => {
            let failure = cause.downcast_ref::<Failure>();
            let kind = match failure {
                Some(failure) => failure.kind,
                None if cause.is::<WorkingCopyChanged>() => ErrorKind::WorkingCopyChanged,
                None if is_timeout(&cause) => ErrorKind::Busy,
                None => ErrorKind::Other,
            };
            let (candidates, failed_edits) = failure
                .map(|failure| (failure.candidates.clone(), failure.edits.clone()))
                .unwrap_or_default();
            Err(Error {
                kind,
                notices,
                candidates,
                failed_edits,
                cause,
            })
        }
    }
}

/// Whether `e` is from waiting too long for a lock.
fn is_timeout(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
}

/// [`run`] for an operation that writes, under the store lock. `op` sets its
/// second argument once it has changed the document. The change is then
/// recorded in the global index, after the lock is released, even if `op`
/// fails later on.
fn run_write<T>(
    store: &Store,
    op: impl FnOnce(&mut Vec<Notice>, &mut bool) -> Result<T>,
) -> OpResult<T> {
    run(|notices| {
        let guard = store.lock()?;
        let mut changed = false;
        let result = op(notices, &mut changed);
        drop(guard);
        if changed {
            record_in_index(store, notices);
        }
        result
    })
}

/// Record in the global index that the document was used. A running daemon
/// watches the index, so this is also how it learns of a change.
fn record_in_index(store: &Store, notices: &mut Vec<Notice>) {
    let mut warnings = Vec::new();
    let path = store.working_copy_path();
    let result = index::try_upsert(&path, &store.stem, None, None, &mut warnings);
    notices.extend(
        warnings
            .into_iter()
            .map(|w| Notice::new(NoticeKind::Index, w)),
    );
    if let Err(e) = result {
        let message = format!("could not update the document index: {e:#}");
        notices.push(Notice::new(NoticeKind::Index, message));
    }
}

/// The agent a write is made for, if any, as the user gave it. The name is only
/// checked when something is recorded, so a malformed one doesn't stop an
/// operation that records nothing.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Agent<'a>(pub(crate) Option<&'a OsStr>);

impl Agent<'_> {
    /// The normalized name. An error if it is malformed.
    pub(crate) fn name(self) -> Result<Option<String>> {
        self.0.map_or(Ok(None), parse_agent)
    }
}

/// Who a write is by.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct By<'a> {
    /// `Name <email>`, if not the configured author.
    pub(crate) author: Option<&'a str>,
    pub(crate) agent: Agent<'a>,
}

/// The configured author, with this agent.
impl<'a> From<Agent<'a>> for By<'a> {
    fn from(agent: Agent<'a>) -> Self {
        By {
            author: None,
            agent,
        }
    }
}

impl By<'_> {
    /// Register them as a contributor, and return the ID, name and email. This
    /// can write to the store.
    fn register(
        self,
        store: &Store,
        notices: &mut Vec<Notice>,
    ) -> Result<(String, String, String)> {
        match self.author {
            Some(author) => register_author(store, author, self.agent),
            None => ensure_contributor(store, self.agent, notices),
        }
    }

    /// Fail if [`By::register`] would for lack of a valid author or agent, and
    /// give the same warning about the author.
    fn check(self, store: &Store, notices: &mut Vec<Notice>) -> Result<()> {
        self.agent.name()?;
        match self.author {
            Some(author) => parse_author_string(author).map(drop),
            None => {
                let (name, email, source) = resolve_author_identity(store)?;
                if source == AuthorSource::Config {
                    warn_if_unusual_author(store, &name, &email, notices);
                }
                Ok(())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------

/// Open the document whose working copy is `file`.
pub(crate) fn open(file: &Path) -> std::result::Result<Store, Error> {
    Store::open_for_file(file).map_err(|cause| Error {
        kind: ErrorKind::NotADocument,
        notices: Vec::new(),
        candidates: Vec::new(),
        failed_edits: Vec::new(),
        cause,
    })
}

/// Open the copy on this machine of the document with this share URL. Only
/// looks in the document index, never on the network. If the URL names a
/// revision, that must be `HEAD`, and its full ID is returned too: `HEAD` can move
/// before an operation takes the lock, so one that commits has to check it again.
pub(crate) fn open_shared(url: &str) -> OpResult<(Store, Option<String>)> {
    run(|notices| {
        let (server, doc_id, _) = crate::cli::parse_verso_url(url)
            .map_err(|e| Failure::new(ErrorKind::InvalidInput, format!("{e:#}")))?;
        let revision = url_revision(url)?;
        let mut warnings = Vec::new();
        let known = index::find_local_copy(&server, &doc_id, &mut warnings);
        let warnings = warnings.into_iter();
        notices.extend(warnings.map(|w| Notice::new(NoticeKind::Index, w)));
        let known = known.context("could not read the document index")?;
        let Some(entry) = known else {
            fail!(
                NotADocument,
                "no copy of {url} is known on this machine; \
                 the user can download it with `verso pull <url>`"
            );
        };
        let store = open(Path::new(&entry.path)).map_err(|e| {
            let message = format!("the copy of {url} at {}: {:#}", entry.path, e.cause);
            Failure::new(ErrorKind::NotADocument, message)
        })?;
        // The index may be outdated, and falls back to another server's document
        // with the same ID.
        let config = store.read_config()?;
        let is_it = config.remotes.values().any(|remote| {
            remote.doc_id == doc_id && crate::cli::same_server_url(&remote.url, &server)
        });
        if !is_it {
            fail!(
                NotADocument,
                "no copy of {url} is known on this machine: {} has the same document ID, \
                 but no remote for {server}; pass its path if it is the one you mean",
                entry.path
            );
        }
        let mut named = None;
        if let Some(revision) = revision {
            let head = store.read_head()?.context("no HEAD revision")?;
            if !head.starts_with(&revision) {
                fail!(
                    HeadMoved,
                    "the URL is for revision {revision}, but HEAD is {head}; \
                     leave the revision out of the URL to use HEAD"
                );
            }
            if revision != head && has_other_revision(&store, &revision, &head)? {
                fail!(
                    Ambiguous,
                    "the URL's revision {revision} matches more than one: give more of the ID"
                );
            }
            named = Some(head);
        }
        #[cfg(test)]
        outside_edit::run(&store);
        Ok((store, named))
    })
}

/// The revision that a share URL names with `?rev=` (protocol §3.5): an ID, or at
/// least 8 characters of one. An error if it names several, or names one as
/// `?revision=` or in the fragment. Those forms aren't links to a revision, but
/// ignoring them would give the caller another revision than the one asked for.
fn url_revision(url: &str) -> Result<Option<String>> {
    let url = reqwest::Url::parse(url)
        .map_err(|e| Failure::new(ErrorKind::InvalidInput, format!("invalid URL: {e}")))?;
    // To read the fragment like a query, also one after a heading (`#intro?rev=…`).
    let mut fragment = url.clone();
    let as_query = url.fragment().map(|f| f.replace('?', "&"));
    fragment.set_query(as_query.as_deref());
    // Without a value it names none: `#revision` is a link to a heading.
    let elsewhere = url
        .query_pairs()
        .filter(|(name, _)| name == "revision")
        .chain(
            fragment
                .query_pairs()
                .filter(|(name, _)| name == "rev" || name == "revision"),
        )
        .any(|(_, value)| !value.is_empty());
    if elsewhere {
        fail!(
            InvalidInput,
            "the URL names a revision in a way that isn't supported: \
             use `?rev=<id>`, before any `#`"
        );
    }
    revision_parameter(url.query_pairs())
}

/// The revision that `rev` names in the query of a document's address (protocol
/// §3.5). It is valid as an ID or a prefix of one, but there may be no such
/// revision, or several.
pub(crate) fn revision_parameter<K: AsRef<str>, V: AsRef<str>>(
    query: impl IntoIterator<Item = (K, V)>,
) -> Result<Option<String>> {
    let mut revisions = query.into_iter().filter(|(name, _)| name.as_ref() == "rev");
    let Some((_, revision)) = revisions.next() else {
        return Ok(None);
    };
    let revision = revision.as_ref();
    if revisions.next().is_some() {
        fail!(InvalidInput, "the URL has more than one `rev`");
    }
    let is_hex = revision
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !(8..=64).contains(&revision.len()) || !is_hex {
        fail!(
            InvalidInput,
            "the URL has an invalid revision {revision:?}: \
             give an ID, or at least its first 8 characters"
        );
    }
    Ok(Some(revision.to_string()))
}

/// Whether the store has a revision other than `rev_id` whose ID starts with `prefix`.
fn has_other_revision(store: &Store, prefix: &str, rev_id: &str) -> Result<bool> {
    let objects = store.verso_dir().join("objects");
    let entries = std::fs::read_dir(&objects)
        .with_context(|| format!("could not read {}", objects.display()))?;
    for entry in entries {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        // The directory has content blobs too. A revision that can't be read is
        // skipped like one: the caller then uses `rev_id`, which does match.
        if name.starts_with(prefix) && name != rev_id && store.read_revision(&name).is_ok() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// How well an anchor is known to match the text at `HEAD`, from best to worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AnchorState {
    Attached,
    Stale,
    Orphaned,
}

impl AnchorState {
    /// The state stored on a comment or suggestion. Re-anchoring doesn't write
    /// a comment whose anchor it left alone, so none stored means attached.
    fn stored(obj: &serde_json::Value) -> Self {
        match obj.get("anchor_state").and_then(|v| v.as_str()) {
            Some("stale") => AnchorState::Stale,
            Some("orphaned") => AnchorState::Orphaned,
            _ => AnchorState::Attached,
        }
    }

    /// The state to report: `None` without an anchor, and for anything not
    /// `open` (an active comment or pending suggestion), as only those are
    /// re-anchored and an older state may no longer be true.
    fn effective(obj: &serde_json::Value, open: bool) -> Option<Self> {
        let anchored = obj.get("anchor").is_some_and(|a| !a.is_null());
        (anchored && open).then(|| Self::stored(obj))
    }
}

/// A string field of a stored object.
fn text(obj: &serde_json::Value, field: &str) -> Option<String> {
    obj.get(field).and_then(|v| v.as_str()).map(String::from)
}

/// The anchor of a stored object, as stored.
fn anchor_of(obj: &serde_json::Value) -> Option<serde_json::Value> {
    obj.get("anchor").filter(|a| !a.is_null()).cloned()
}

/// Whether a stored object is a `comment` or a `suggestion`. One without a type
/// is a comment (protocol §4.2).
fn is_type(obj: &serde_json::Value, obj_type: &str) -> bool {
    match obj.get("type") {
        None | Some(serde_json::Value::Null) => obj_type == "comment",
        Some(value) => value.as_str() == Some(obj_type),
    }
}

/// The contributor of a stored object, for showing to people.
fn author_of(obj: &serde_json::Value, id: &str, contributors: &[Contributor]) -> String {
    let inline = |field| obj.get(field).and_then(|v| v.as_str());
    contributor_display(
        contributors,
        id,
        inline("contributor_name"),
        inline("contributor_email"),
    )
}

/// A comment or reply. Read leniently: a record with fields missing is listed.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct CommentInfo {
    pub(crate) id: String,
    /// `active`, `resolved` or `deleted`.
    pub(crate) status: String,
    pub(crate) thread_id: Option<String>,
    pub(crate) parent_comment_id: Option<String>,
    /// Contributor ID.
    pub(crate) contributor: String,
    /// The contributor as shown to people.
    pub(crate) author: String,
    pub(crate) body: String,
    pub(crate) created_at: Option<String>,
    pub(crate) last_modified: Option<String>,
    pub(crate) resolved_at: Option<String>,
    pub(crate) resolved_by: Option<String>,
    /// `None` for a reply or a comment on the whole document.
    pub(crate) anchor: Option<serde_json::Value>,
    /// Set if the comment is active and has an anchor.
    pub(crate) anchor_state: Option<AnchorState>,
    /// The state as stored, which `comment list --all` shows on resolved
    /// comments too.
    #[serde(skip)]
    pub(crate) stored_anchor_state: AnchorState,
}

impl CommentInfo {
    fn read(obj: &serde_json::Value, contributors: &[Contributor]) -> Self {
        let status = text(obj, "status").unwrap_or_else(|| "unknown".to_string());
        let contributor = text(obj, "contributor").unwrap_or_else(|| "?".to_string());
        CommentInfo {
            id: text(obj, "id").unwrap_or_else(|| "?".to_string()),
            thread_id: text(obj, "thread_id"),
            parent_comment_id: text(obj, "parent_comment_id"),
            author: author_of(obj, &contributor, contributors),
            contributor,
            body: text(obj, "body").unwrap_or_default(),
            created_at: text(obj, "created_at"),
            last_modified: text(obj, "last_modified"),
            resolved_at: text(obj, "resolved_at"),
            resolved_by: text(obj, "resolved_by"),
            anchor: anchor_of(obj),
            anchor_state: AnchorState::effective(obj, status == "active"),
            stored_anchor_state: AnchorState::stored(obj),
            status,
        }
    }
}

/// A suggested replacement. Read leniently, like [`CommentInfo`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SuggestionInfo {
    pub(crate) id: String,
    /// `pending`, `accepted`, `rejected` or `not_applicable`.
    pub(crate) status: String,
    /// Contributor ID.
    pub(crate) contributor: String,
    /// The contributor as shown to people.
    pub(crate) author: String,
    pub(crate) created_at: Option<String>,
    pub(crate) last_modified: Option<String>,
    pub(crate) anchor: Option<serde_json::Value>,
    /// Set if the suggestion is pending and has an anchor.
    pub(crate) anchor_state: Option<AnchorState>,
    /// Empty to delete the anchored text.
    pub(crate) replacement: String,
    pub(crate) applied_at: Option<String>,
    pub(crate) applied_in_rev: Option<String>,
    pub(crate) accepted_by: Option<String>,
    pub(crate) rejected_by: Option<String>,
    pub(crate) rejection_reason: Option<String>,
}

impl SuggestionInfo {
    fn read(obj: &serde_json::Value, contributors: &[Contributor]) -> Self {
        let status = text(obj, "status").unwrap_or_else(|| "?".to_string());
        let contributor = text(obj, "contributor").unwrap_or_default();
        SuggestionInfo {
            id: text(obj, "id").unwrap_or_else(|| "?".to_string()),
            author: author_of(obj, &contributor, contributors),
            contributor,
            created_at: text(obj, "created_at"),
            last_modified: text(obj, "last_modified"),
            anchor: anchor_of(obj),
            anchor_state: AnchorState::effective(obj, status == "pending"),
            replacement: text(obj, "replacement").unwrap_or_default(),
            applied_at: text(obj, "applied_at"),
            applied_in_rev: text(obj, "applied_in_rev"),
            accepted_by: text(obj, "accepted_by"),
            rejected_by: text(obj, "rejected_by"),
            rejection_reason: text(obj, "rejection_reason"),
            status,
        }
    }

    /// The text it replaces.
    pub(crate) fn original(&self) -> &str {
        let exact = self.anchor.as_ref().and_then(|a| a.get("exact"));
        exact.and_then(|v| v.as_str()).unwrap_or("")
    }
}

/// The state of a document's working copy, comments and suggestions.
#[derive(Debug, Serialize)]
pub(crate) struct Status {
    pub(crate) head: String,
    /// The contributor of `head`, as shown to people.
    pub(crate) author: String,
    pub(crate) message: Option<String>,
    /// Whether the text differs from `head`, or `assets` has changes to commit.
    pub(crate) modified: bool,
    /// As in [`ReviewStatus`].
    pub(crate) open_threads: usize,
    /// Threads whose first comment is resolved, whatever the status of its replies.
    pub(crate) resolved_threads: usize,
    pub(crate) pending_suggestions: usize,
    pub(crate) accepted_suggestions: usize,
    /// `None` if the assets can't be checked, for the reason in `assets_error`.
    pub(crate) assets: Option<AssetStatus>,
    #[serde(serialize_with = "serialize_error")]
    pub(crate) assets_error: Option<anyhow::Error>,
}

fn serialize_error<S: serde::Serializer>(
    error: &Option<anyhow::Error>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    error
        .as_ref()
        .map(|e| format!("{e:#}"))
        .serialize(serializer)
}

pub(crate) fn status(store: &Store) -> OpResult<Status> {
    run(|notices| {
        record_in_index(store, notices);

        let _guard = store.read_lock()?;
        let head = store.read_head()?.context("no HEAD revision")?;
        let head_rev = store.read_revision(&head)?;

        let content = store.read_working_copy()?;
        let canonical = canon::canonicalize(&content);
        let text_modified = head_rev.content_hash != canon::content_hash(&canonical);

        let comments = store.read_comments()?;
        let roots = thread_roots(&comments);
        let count_suggestions = |status: &str| {
            let counted = |obj: &&serde_json::Value| {
                is_type(obj, "suggestion") && text(obj, "status").as_deref() == Some(status)
            };
            comments.iter().filter(counted).count()
        };

        // A broken asset setup shouldn't hide the rest.
        let (assets, assets_error) = match asset_status(store, &canonical, &head_rev.assets) {
            Ok(assets) => (Some(assets), None),
            Err(e) => (None, Some(e)),
        };
        let modified = text_modified || assets.as_ref().is_some_and(AssetStatus::has_changes);

        Ok(Status {
            head,
            author: format_contributor_display(store, &head_rev.contributor),
            modified,
            open_threads: count_threads(&comments, &roots, "active"),
            resolved_threads: count_threads(&comments, &roots, "resolved"),
            pending_suggestions: count_suggestions("pending"),
            accepted_suggestions: count_suggestions("accepted"),
            assets,
            assets_error,
            message: head_rev.message,
        })
    })
}

/// Which blocks [`read`] returns, and how much of each.
#[derive(Debug, Clone, Default)]
pub(crate) struct ReadOptions<'a> {
    /// Keep only blocks containing this, ignoring case and how much whitespace
    /// there is, so that it can match across a line break.
    pub(crate) grep: Option<&'a str>,
    /// How many of the blocks left by `grep` to skip.
    pub(crate) offset: usize,
    /// The most blocks to return.
    pub(crate) limit: Option<usize>,
    /// The most characters (USVs) of a block's text to return.
    pub(crate) max_block_chars: Option<usize>,
}

/// The text of a document, or some of its blocks.
#[derive(Debug, Serialize)]
pub(crate) struct Document {
    pub(crate) head: String,
    /// Whether the text differs from `head`.
    pub(crate) modified: bool,
    /// How many blocks the document has.
    pub(crate) total_blocks: usize,
    /// How many of them contain the text searched for. All of them, without a
    /// search.
    pub(crate) matching_blocks: usize,
    pub(crate) blocks: Vec<ReadBlock>,
    /// The working copy, exactly as it is on disk.
    #[serde(skip)]
    pub(crate) working_copy: String,
    /// The working copy canonicalized, which is what the blocks are in.
    #[serde(skip)]
    canonical: String,
    /// Whether only blocks containing some text were asked for.
    #[serde(skip)]
    searched: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct ReadBlock {
    /// The number of blocks before it in the document.
    pub(crate) index: usize,
    /// Names the whole block, even if `text` is cut.
    pub(crate) token: String,
    pub(crate) kind: blocks::BlockKind,
    /// 1-based, in the canonical text, as `--line` counts them.
    pub(crate) start_line: usize,
    /// Inclusive.
    pub(crate) end_line: usize,
    pub(crate) text: String,
    /// Whether `text` is only the start of the block's text.
    pub(crate) cut: bool,
    #[serde(skip)]
    block: Block,
}

/// Read the working copy.
pub(crate) fn read(store: &Store, options: &ReadOptions) -> OpResult<Document> {
    run(|notices| {
        let (head, head_rev, working_copy) = {
            let _guard = store.read_lock()?;
            let head = store.read_head()?.context("no HEAD revision")?;
            let head_rev = store.read_revision(&head)?;
            (head, head_rev, store.read_working_copy()?)
        };
        let canonical = canon::canonicalize(&working_copy);
        let modified = head_rev.content_hash != canon::content_hash(&canonical);
        if modified {
            let message = "the working copy has uncommitted changes, which are included here";
            notices.push(Notice::new(NoticeKind::Uncommitted, message));
        }

        let all = blocks::split(&canonical);
        let total_blocks = all.len();
        let needle = options
            .grep
            .map(|text| fold_for_search(&canonicalize_quote(text)));
        let matching: Vec<(usize, Block)> = all
            .into_iter()
            .enumerate()
            .filter(|(_, block)| {
                needle
                    .as_ref()
                    .is_none_or(|needle| fold_for_search(block.text(&canonical)).contains(needle))
            })
            .collect();
        let matching_blocks = matching.len();

        let blocks = matching
            .into_iter()
            .skip(options.offset)
            .take(options.limit.unwrap_or(usize::MAX))
            .map(|(index, block)| {
                let whole = block.text(&canonical);
                let cut_at = options
                    .max_block_chars
                    .and_then(|max| whole.char_indices().nth(max))
                    .map(|(at, _)| at);
                ReadBlock {
                    index,
                    token: block.token.clone(),
                    kind: block.kind,
                    start_line: block.start_line,
                    end_line: block.end_line,
                    text: whole[..cut_at.unwrap_or(whole.len())].to_string(),
                    cut: cut_at.is_some(),
                    block,
                }
            })
            .collect();

        Ok(Document {
            head,
            modified,
            total_blocks,
            matching_blocks,
            blocks,
            working_copy,
            canonical,
            searched: options.grep.is_some(),
        })
    })
}

/// For comparing text ignoring case and the amount of whitespace. Each character
/// is folded by itself, unlike in `str::to_lowercase`, so part of a text folds as
/// it does within the whole. Going by way of uppercase makes `ς` equal `σ`, and
/// `ß` equal `ss`. The result is normalized (NFC), as changing case can compose
/// or decompose characters.
fn fold_for_search(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut after_space = false;
    for c in text.chars() {
        if !c.is_whitespace() {
            out.extend(c.to_uppercase().flat_map(char::to_lowercase));
        } else if !after_space {
            out.push(' ');
        }
        after_space = c.is_whitespace();
    }
    out.nfc().collect()
}

impl Document {
    /// The blocks as Markdown: the lines they are on, so with list markers and
    /// code fences. What is between two consecutive blocks is kept, and a blank
    /// line stands for blocks left out. With `anchors`, each block follows a
    /// line with its token in brackets.
    pub(crate) fn to_markdown(&self, anchors: bool) -> String {
        let content = &self.canonical;
        if self.total_blocks == 0 && !self.searched {
            return content.clone();
        }
        let mut out = String::new();
        // How much of `content` has been dealt with, and how many blocks.
        let (mut at, mut next) = (0, 0);
        for ReadBlock {
            index,
            token,
            text,
            cut,
            block,
            ..
        } in &self.blocks
        {
            let outer = &block.outer_bytes;
            let first = content[..outer.start].rfind('\n').map_or(0, |i| i + 1);
            let last = content[outer.end..]
                .find('\n')
                .map_or(content.len(), |i| outer.end + i + 1);
            if *index != next {
                if !out.is_empty() {
                    out.push('\n');
                }
            } else if next > 0 || !self.searched {
                out.push_str(&content[at..first]);
            }
            if anchors {
                out.push_str(&format!("[{token}]\n"));
            }
            out.push_str(&content[first..block.bytes.start]);
            out.push_str(text);
            if *cut {
                let left_out = block.text(content)[text.len()..].chars().count();
                out.push_str(&format!("… [{left_out} more characters]"));
            }
            out.push_str(&content[block.bytes.end..last]);
            (at, next) = (last, index + 1);
        }
        if next == self.total_blocks && !self.searched {
            out.push_str(&content[at..]);
        }
        out
    }
}

/// A revision in the history of a document.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum LogEntry {
    Readable {
        revision: Revision,
        /// The contributor as shown to people.
        author: String,
    },
    /// The revision is missing or corrupt, so its ancestors aren't listed.
    Unreadable { rev_id: String, error: String },
}

/// Part of the history of a document.
#[derive(Debug, Serialize)]
pub(crate) struct Log {
    pub(crate) entries: Vec<LogEntry>,
    /// How many more revisions there are.
    pub(crate) remaining: usize,
}

/// `HEAD` and its ancestors, breadth first, at most `limit` of them. All are read,
/// to count them, but no more than that are kept.
pub(crate) fn log(store: &Store, limit: Option<usize>) -> OpResult<Log> {
    run(|notices| {
        let _guard = store.read_lock()?;
        let head = store.read_head()?.context("no HEAD revision")?;
        let contributors = store.read_contributors().unwrap_or_default();

        let mut queue = std::collections::VecDeque::new();
        let mut visited = std::collections::HashSet::new();
        let mut entries: Vec<LogEntry> = Vec::new();
        let limit = limit.unwrap_or(usize::MAX);

        queue.push_back(head);
        while let Some(rev_id) = queue.pop_front() {
            if !visited.insert(rev_id.clone()) {
                continue;
            }
            match store.read_revision(&rev_id) {
                Ok(revision) => {
                    for parent in &revision.parents {
                        if !visited.contains(parent) {
                            queue.push_back(parent.clone());
                        }
                    }
                    if entries.len() >= limit {
                        continue;
                    }
                    let author =
                        contributor_display(&contributors, &revision.contributor, None, None);
                    entries.push(LogEntry::Readable { revision, author });
                }
                Err(e) => {
                    let message =
                        format!("{e:#}\n  (ancestor history beyond this revision is not shown)");
                    notices.push(Notice::new(NoticeKind::History, message));
                    if entries.len() >= limit {
                        continue;
                    }
                    entries.push(LogEntry::Unreadable {
                        rev_id,
                        error: format!("{}", e),
                    });
                }
            }
        }

        let remaining = visited.len() - entries.len();
        Ok(Log { entries, remaining })
    })
}

/// The active comments in open threads, or with `all` every comment, in the order
/// they are stored.
pub(crate) fn list_comments(store: &Store, all: bool) -> OpResult<Vec<CommentInfo>> {
    run(|_| {
        let _guard = store.read_lock()?;
        let comments = store.read_comments()?;
        let contributors = store.read_contributors().unwrap_or_default();
        let roots = thread_roots(&comments);
        let is_active = |i: usize| text(&comments[i], "status").as_deref() == Some("active");
        Ok((0..comments.len())
            .filter(|&i| is_type(&comments[i], "comment"))
            .filter(|&i| all || is_active(i) && is_active(roots[i].unwrap_or(i)))
            .map(|i| CommentInfo::read(&comments[i], &contributors))
            .collect())
    })
}

/// The pending suggestions, or with `all` the decided ones too.
pub(crate) fn list_suggestions(store: &Store, all: bool) -> OpResult<Vec<SuggestionInfo>> {
    run(|_| {
        let _guard = store.read_lock()?;
        let comments = store.read_comments()?;
        let contributors = store.read_contributors().unwrap_or_default();
        Ok(comments
            .iter()
            .filter(|obj| is_type(obj, "suggestion"))
            .map(|obj| SuggestionInfo::read(obj, &contributors))
            .filter(|suggestion| all || suggestion.status == "pending")
            .collect())
    })
}

/// A comment that isn't a reply, and the replies to it.
#[derive(Debug, Serialize)]
pub(crate) struct Thread {
    pub(crate) comment: CommentInfo,
    /// Oldest first (spec §15.1).
    pub(crate) replies: Vec<CommentInfo>,
}

#[derive(Debug, Serialize)]
pub(crate) struct Annotations {
    pub(crate) head: String,
    pub(crate) threads: Vec<Thread>,
    pub(crate) suggestions: Vec<SuggestionInfo>,
    /// By the ID of a thread's first comment or a suggestion, where in the text
    /// of `head` it is, if that is known.
    pub(crate) locations: HashMap<String, Location>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Location {
    /// The token of the block it is in or, if it spans several, starts in.
    /// `None` outside of any block.
    pub(crate) token: Option<String>,
    /// The line it starts on (1-based).
    pub(crate) line: usize,
}

/// For each of `records`, the index of the first comment of the thread it is in:
/// its own, if it isn't a reply. `None` if that comment is missing, and for what
/// isn't a comment.
///
/// `thread_id` is only trusted if it names a comment that isn't a reply. Old
/// records have none, and replies to those can have the ID of another reply.
fn thread_roots(records: &[serde_json::Value]) -> Vec<Option<usize>> {
    let field = |i: usize, name: &str| records[i].get(name).and_then(|v| v.as_str());
    let comments = || (0..records.len()).filter(|&i| is_type(&records[i], "comment"));
    let by_id: HashMap<&str, usize> = comments()
        .filter_map(|i| Some((field(i, "id")?, i)))
        .collect();

    let mut roots = vec![None; records.len()];
    // Each comment is looked at once, however long the chains of replies are.
    let mut visited = vec![false; records.len()];
    for start in comments() {
        let mut path = Vec::new();
        let mut at = start;
        let root = loop {
            if visited[at] {
                // Still `None` if it is on this path: the replies go in a circle.
                break roots[at];
            }
            visited[at] = true;
            path.push(at);
            let Some(parent) = field(at, "parent_comment_id") else {
                break Some(at);
            };
            let thread = field(at, "thread_id").and_then(|id| by_id.get(id));
            if let Some(&root) = thread.filter(|&&i| field(i, "parent_comment_id").is_none()) {
                break Some(root);
            }
            match by_id.get(parent) {
                Some(&parent) => at = parent,
                None => break None,
            }
        };
        for i in path {
            roots[i] = root;
        }
    }
    roots
}

/// The ID of the first comment of the thread that the comment `id` is in, see
/// [`thread_roots`].
fn thread_root<'a>(records: &'a [serde_json::Value], id: &str) -> Option<&'a str> {
    let has_id = |obj: &serde_json::Value| {
        is_type(obj, "comment") && obj.get("id").and_then(|v| v.as_str()) == Some(id)
    };
    let at = records.iter().position(has_id)?;
    records[thread_roots(records)[at]?].get("id")?.as_str()
}

/// How many threads have a first comment with this status. A reply whose thread is
/// missing is one by itself, as in [`threads`].
fn count_threads(records: &[serde_json::Value], roots: &[Option<usize>], status: &str) -> usize {
    let counted = |&(i, obj): &(usize, &serde_json::Value)| {
        is_type(obj, "comment")
            && roots[i].unwrap_or(i) == i
            && obj.get("status").and_then(|v| v.as_str()) == Some(status)
    };
    records.iter().enumerate().filter(counted).count()
}

/// The comments in `records` by thread: the open threads with their active
/// replies or, with `all`, everything there is. Resolving a thread only changes
/// its first comment, so that says whether the thread is open.
fn threads(records: &[serde_json::Value], contributors: &[Contributor], all: bool) -> Vec<Thread> {
    let thread = |obj| Thread {
        comment: CommentInfo::read(obj, contributors),
        replies: Vec::new(),
    };
    let roots = thread_roots(records);
    let mut threads = Vec::new();
    // Where in `threads` each first comment is, by its index in `records`.
    let mut places = HashMap::new();
    for (i, obj) in records.iter().enumerate() {
        if roots[i] == Some(i) {
            places.insert(i, threads.len());
            threads.push(thread(obj));
        }
    }
    for (i, obj) in records.iter().enumerate() {
        match roots[i] {
            Some(root) if root == i => {}
            Some(root) => {
                let reply = CommentInfo::read(obj, contributors);
                threads[places[&root]].replies.push(reply);
            }
            // Its thread is missing. Listed by itself rather than left out.
            None if is_type(obj, "comment") => threads.push(thread(obj)),
            None => {}
        }
    }
    if !all {
        threads.retain(|thread| thread.comment.status == "active");
    }
    for Thread { replies, .. } in &mut threads {
        if !all {
            replies.retain(|reply| reply.status == "active");
        }
        // By time rather than as text, as the precision and offset can differ.
        replies.sort_by_cached_key(|reply| {
            let at = reply.created_at.as_deref().and_then(parse_instant);
            (at, reply.id.clone())
        });
    }
    threads
}

/// The open threads with their active replies, and the pending suggestions.
/// With `all`, everything there is.
pub(crate) fn list_annotations(store: &Store, all: bool) -> OpResult<Annotations> {
    run(|_| {
        let _guard = store.read_lock()?;
        let head = store.read_head()?.context("no HEAD revision")?;
        let content = head_text(store)?;
        let records = store.read_comments()?;
        let contributors = store.read_contributors().unwrap_or_default();

        let threads = threads(&records, &contributors, all);
        let suggestions: Vec<SuggestionInfo> = records
            .iter()
            .filter(|obj| is_type(obj, "suggestion"))
            .map(|obj| SuggestionInfo::read(obj, &contributors))
            .filter(|suggestion| all || suggestion.status == "pending")
            .collect();

        let comments = threads.iter().map(|t| (&t.comment.id, &t.comment.anchor));
        // The offsets of what isn't attached are for the text before that, whatever its
        // `rev`: those made on an uncommitted text have that of HEAD.
        let attached: HashSet<String> = (records.iter())
            .filter(|obj| AnchorState::stored(obj) == AnchorState::Attached)
            .filter_map(|obj| text(obj, "id"))
            .collect();
        let anchors = (comments.chain(suggestions.iter().map(|s| (&s.id, &s.anchor))))
            .filter(|(id, _)| attached.contains(*id));
        let locations = locate(&head, &content, anchors);
        Ok(Annotations {
            head,
            threads,
            suggestions,
            locations,
        })
    })
}

/// Where each of the `anchors` is in `content`, the text of revision `head`, by
/// the ID given with it. Leaves out those for another revision, such as those of
/// orphaned and closed ones: their offsets say nothing about this text.
fn locate<'a>(
    head: &str,
    content: &str,
    anchors: impl Iterator<Item = (&'a String, &'a Option<serde_json::Value>)>,
) -> HashMap<String, Location> {
    let blocks = blocks::split(content);
    // In characters, as anchors count.
    let mut at = 0;
    let line_starts: Vec<usize> = content
        .split_inclusive('\n')
        .map(|line| {
            let start = at;
            at += line.chars().count();
            start
        })
        .collect();
    anchors
        .filter_map(|(id, anchor)| {
            let anchor = anchor.as_ref()?;
            if anchor.get("rev")?.as_str()? != head {
                return None;
            }
            let offset = |name| usize::try_from(anchor.get(name)?.as_u64()?).ok();
            let (start, end) = (offset("start")?, offset("end")?);
            // The first block that some of the text is in. Blocks are in order.
            let block = blocks.get(blocks.partition_point(|block| block.end <= start));
            let location = Location {
                token: block
                    .filter(|block| block.start < end)
                    .map(|block| block.token.clone()),
                line: line_starts.partition_point(|&line| line <= start),
            };
            Some((id.clone(), location))
        })
        .collect()
}

/// What there is to review in a document.
#[derive(Debug, Serialize)]
pub(crate) struct ReviewStatus {
    pub(crate) head: String,
    /// Whether the text differs from `head`.
    pub(crate) modified: bool,
    /// How many threads [`list_annotations`] lists.
    pub(crate) open_threads: usize,
    pub(crate) pending_suggestions: usize,
}

/// A part of [`status`] that writes nothing, not even to the index, and doesn't
/// read the assets, which can be large.
pub(crate) fn review_status(store: &Store) -> OpResult<ReviewStatus> {
    run(|_| {
        let _guard = store.read_lock()?;
        let head = store.read_head()?.context("no HEAD revision")?;
        let head_rev = store.read_revision(&head)?;
        let canonical = canon::canonicalize(&store.read_working_copy()?);
        let records = store.read_comments()?;
        let pending = |obj: &&serde_json::Value| {
            is_type(obj, "suggestion") && text(obj, "status").as_deref() == Some("pending")
        };
        Ok(ReviewStatus {
            head,
            modified: head_rev.content_hash != canon::content_hash(&canonical),
            open_threads: count_threads(&records, &thread_roots(&records), "active"),
            pending_suggestions: records.iter().filter(pending).count(),
        })
    })
}

/// A comment to add.
#[derive(Default)]
pub(crate) struct NewComment<'a> {
    pub(crate) body: &'a str,
    /// The text it is about, or `None` for the whole document.
    pub(crate) target: Option<AnchorTarget>,
    /// ID, or unique prefix, of the comment this replies to. A reply has no
    /// `target` (spec §15.3).
    pub(crate) reply_to: Option<&'a str>,
    /// `Name <email>`, if not the configured author.
    pub(crate) author: Option<&'a str>,
    /// RFC 3339, if not now.
    pub(crate) timestamp: Option<&'a str>,
}

pub(crate) fn add_comment(store: &Store, new: NewComment, agent: Agent) -> OpResult<CommentInfo> {
    run_write(store, |notices, changed| {
        if new.target.is_some() && new.reply_to.is_some() {
            fail!(InvalidInput, "a reply can't be anchored to text");
        }

        let created_at = match new.timestamp {
            Some(ts) => {
                // Validate and normalize to millisecond-precision UTC
                let dt = chrono::DateTime::parse_from_rfc3339(ts).with_context(|| {
                    let message = format!("invalid ISO 8601 timestamp: {}", ts);
                    Failure::new(ErrorKind::InvalidInput, message)
                })?;
                dt.with_timezone(&chrono::Utc)
                    .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                    .to_string()
            }
            None => now_iso8601(),
        };
        // Spec §4.2
        let body: String = new.body.nfc().collect();

        let anchor = match &new.target {
            Some(target) => Some(comment_anchor(store, target)?),
            None => None,
        };

        // Read comments once for `reply_to` and the collision check below
        let existing = store.read_comments()?;

        // For a reply, find the parent comment and derive thread_id and
        // parent_comment_id. For top-level comments, thread_id = own id.
        let (parent_comment_id, thread_id_for_reply) = if let Some(reply_to) = new.reply_to {
            let parent = resolve_comment_by_id(&existing, reply_to)?;
            let parent_id = text(parent, "id").context("parent comment has no id")?;
            // Inherit thread root; fall back to parent's own thread, or its own id,
            // or for a thread whose first comment is missing.
            let thread = thread_root(&existing, &parent_id)
                .map(String::from)
                .or_else(|| text(parent, "thread_id"))
                .unwrap_or_else(|| parent_id.clone());
            (Some(parent_id), Some(thread))
        } else {
            (None, None)
        };

        // Only now, as this can write to the store.
        let by = By {
            author: new.author,
            agent,
        };
        let (contributor_id, contributor_name, contributor_email) = by.register(store, notices)?;

        let id = objects::compute_comment_id(
            &contributor_id,
            &created_at,
            &body,
            parent_comment_id.as_deref(),
            anchor.as_ref(),
        );

        // Guard against ID collision (e.g. duplicate comment within same millisecond)
        if existing
            .iter()
            .any(|c| c.get("id").and_then(|v| v.as_str()) == Some(&id))
        {
            bail!("comment ID collision ({}); please retry", id);
        }

        let thread_id = thread_id_for_reply.unwrap_or_else(|| id.clone());

        let comment = Comment {
            id,
            obj_type: "comment".to_string(),
            thread_id,
            parent_comment_id,
            contributor: contributor_id,
            contributor_name: Some(contributor_name),
            contributor_email: Some(contributor_email),
            body,
            created_at: created_at.clone(),
            last_modified: created_at,
            anchor,
            status: "active".to_string(),
            resolved_at: None,
            resolved_by: None,
            deleted_at: None,
        };
        let info = append_comment(store, &comment)?;
        *changed = true;
        Ok(info)
    })
}

/// Store `comment` and return it as listed.
fn append_comment(store: &Store, comment: &Comment) -> Result<CommentInfo> {
    let json = serde_json::to_string(comment).context("failed to serialize comment")?;
    store.append_comment(&json)?;
    let contributors = store.read_contributors().unwrap_or_default();
    let obj = serde_json::to_value(comment).context("failed to serialize comment")?;
    Ok(CommentInfo::read(&obj, &contributors))
}

/// Resolve the comment with this ID or unique prefix. If it is a reply, that
/// leaves its thread open.
pub(crate) fn resolve_comment<'a>(
    store: &Store,
    comment_id: &str,
    by: impl Into<By<'a>>,
) -> OpResult<CommentInfo> {
    resolve_comment_as(store, comment_id, false, by.into())
}

/// Resolve the thread whose first comment has this ID or unique prefix. Fails for
/// a reply, unless its thread is missing: [`threads`] lists that as a thread.
pub(crate) fn resolve_thread<'a>(
    store: &Store,
    comment_id: &str,
    by: impl Into<By<'a>>,
) -> OpResult<CommentInfo> {
    resolve_comment_as(store, comment_id, true, by.into())
}

fn resolve_comment_as(
    store: &Store,
    comment_id: &str,
    only_threads: bool,
    by: By,
) -> OpResult<CommentInfo> {
    run_write(store, |notices, changed| {
        let comments = store.read_comments()?;

        let matched = resolve_comment_by_id(&comments, comment_id)?;
        if only_threads {
            let id = text(matched, "id").context("comment has no id")?;
            if let Some(root) = thread_root(&comments, &id).filter(|r| *r != id) {
                fail!(
                    InvalidInput,
                    "comment {id} is a reply; to resolve its thread, pass the ID of the \
                     thread's first comment, {root}"
                );
            }
        }
        let mut matched = matched.clone();
        // It may have none, see `is_type`.
        matched["type"] = "comment".into();
        let mut comment: Comment =
            serde_json::from_value(matched).context("failed to deserialize comment")?;

        if comment.status == "resolved" {
            fail!(NotActive, "comment {} is already resolved", comment.id);
        } else if comment.status != "active" {
            fail!(
                NotActive,
                "comment {} has status {:?} and cannot be resolved (only active comments may be resolved)",
                comment.id,
                comment.status
            );
        }

        let (resolver, _, _) = by.register(store, notices)?;
        let resolved_at = now_iso8601();

        comment.status = "resolved".to_string();
        comment.resolved_at = Some(resolved_at.clone());
        comment.resolved_by = Some(resolver);
        comment.last_modified =
            crate::time::next_last_modified(Some(&comment.last_modified), &resolved_at);
        let info = append_comment(store, &comment)?;
        *changed = true;
        Ok(info)
    })
}

/// Suggest replacing `target` in `HEAD`'s text with `replacement`, or deleting
/// it if that is empty. `author` is `Name <email>`, if not the configured one.
pub(crate) fn create_suggestion(
    store: &Store,
    target: &AnchorTarget,
    replacement: &str,
    author: Option<&str>,
    agent: Agent,
) -> OpResult<SuggestionInfo> {
    run_write(store, |notices, changed| {
        let anchor = suggestion_anchor(store, target)?;

        // NFC-normalize replacement text per spec Section 3.7
        let replacement_nfc: String = replacement.nfc().collect();

        let (contributor_id, contributor_name, contributor_email) =
            By { author, agent }.register(store, notices)?;
        let created_at = now_iso8601();
        let id = compute_suggestion_id(&contributor_id, &created_at, &replacement_nfc, &anchor);

        let suggestion = Suggestion {
            id,
            obj_type: "suggestion".to_string(),
            contributor: contributor_id,
            contributor_name: Some(contributor_name),
            contributor_email: Some(contributor_email),
            created_at: created_at.clone(),
            last_modified: created_at,
            anchor,
            replacement: replacement_nfc,
            status: "pending".to_string(),
            applied_at: None,
            applied_in_rev: None,
            accepted_by: None,
            rejected_by: None,
            rejection_reason: None,
        };

        let obj = serde_json::to_value(&suggestion)?;
        store.append_comment(&serde_json::to_string(&suggestion)?)?;
        *changed = true;
        Ok(suggestion_info(store, &obj))
    })
}

/// The text of `HEAD`.
pub(crate) fn head_text(store: &Store) -> Result<String> {
    let head = store.read_head()?.context("no HEAD revision")?;
    let hash = store.read_revision(&head)?.content_hash;
    Ok(String::from_utf8(store.read_object(&hash)?)?)
}

fn suggestion_info(store: &Store, obj: &serde_json::Value) -> SuggestionInfo {
    SuggestionInfo::read(obj, &store.read_contributors().unwrap_or_default())
}

/// The text of the revision an anchor names, if it is here.
pub(crate) fn revision_text(store: &Store, rev: &str) -> Option<String> {
    if !crate::serve::is_well_formed_rev(rev) {
        return None;
    }
    let hash = store.read_revision(rev).ok()?.content_hash;
    String::from_utf8(store.read_object(&hash).ok()?).ok()
}

/// Where byte `at` of `raw` is in `canonical`, its canonical form. Where that has less
/// whitespace, it is the end of what is left.
pub(crate) fn canonical_offset(raw: &str, canonical: &str, at: usize) -> usize {
    // The end of a text is canonicalized differently, so don't let it be the end.
    let before = canon::canonicalize(&format!("{}x", &raw[..at]));
    let before = &before[..before.len() - "x\n".len()];
    let same = before.chars().zip(canonical.chars());
    same.take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum()
}

/// Whether two ranges have text in common, or an empty one is inside the other.
fn ranges_overlap(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

/// A suggestion that is being accepted.
pub(crate) struct Accepted<'a> {
    pub(crate) id: &'a str,
    pub(crate) anchor: &'a Anchor,
    pub(crate) replacement: &'a str,
    /// The range of the canonicalized file that is replaced.
    pub(crate) replaced: Range<usize>,
}

/// The file an accepted suggestion changes, to find anchors in.
pub(crate) struct AcceptTarget<'a> {
    store: &'a Store,
    /// `HEAD` and its text, if there is one.
    head: Option<(&'a str, &'a str)>,
    /// The file, canonicalized.
    text: &'a str,
    /// The file as it is.
    content: &'a str,
    /// The file, for anchors on `HEAD`.
    file: AnchoredText<'a>,
    /// The file, for offsets that can only be for the text of `HEAD`.
    from_head: AnchoredText<'a>,
}

/// Why the text of an anchor wasn't found.
#[derive(Debug)]
pub(crate) struct NotLocated {
    /// It was lost between the anchor's revision and `HEAD`, not in the file.
    pub(crate) in_head: bool,
    /// Why it isn't certain which text it is, or `None` if there is no such text.
    pub(crate) unsure: Option<UnsureAnchor>,
}

type Located = std::result::Result<Range<usize>, NotLocated>;

impl<'a> AcceptTarget<'a> {
    /// `text` is `content`, the file, canonicalized.
    pub(crate) fn new(
        store: &'a Store,
        text: &'a str,
        content: &'a str,
        head: Option<(&'a str, &'a str)>,
    ) -> Self {
        let committed = head.map(|(_, text)| text);
        AcceptTarget {
            store,
            head,
            text,
            content,
            file: AnchoredText::new(text, content, committed),
            from_head: AnchoredText::new(text, "", committed),
        }
    }

    /// Where the text of each of `anchors`, all on revision `rev`, is in the
    /// canonicalized file. `None` if `rev` isn't here.
    ///
    /// It needn't be `HEAD`: a browser can make an anchor just after another
    /// commit. The text is then followed to `HEAD` first, as that can have other
    /// copies of it.
    pub(crate) fn locate(&self, rev: &str, anchors: &[&Anchor]) -> Option<Vec<Located>> {
        let find = |text: &AnchoredText, anchor: &Anchor, in_head| match text.locate(anchor) {
            Ok(Some(at)) => Ok(at),
            Ok(None) => Err(NotLocated {
                in_head,
                unsure: None,
            }),
            Err(unsure) => Err(NotLocated {
                in_head,
                unsure: Some(unsure),
            }),
        };
        let (head, head_text) = match self.head {
            Some(head) if head.0 != rev => head,
            _ => {
                let in_file = anchors.iter().map(|a| find(&self.file, a, false));
                return Some(in_file.collect());
            }
        };
        let older = revision_text(self.store, rev)?;
        let to_head = AnchoredText::new(head_text, "", Some(&older));
        let locate = |anchor: &&Anchor| {
            let at = find(&to_head, anchor, true)?;
            let start = head_text[..at.start].chars().count();
            let end = start + head_text[at].chars().count();
            find(
                &self.from_head,
                &build_anchor(head_text, head, start, end),
                false,
            )
        };
        Some(anchors.iter().map(locate).collect())
    }

    /// Which of `others` overlap `accepted`, all on revision `rev`, going by their
    /// offsets alone. Those can be for the text of `rev` or, if that is `HEAD`, for the
    /// file. If they fit both, the two must overlap in both to do so for certain.
    fn overlap_by_offsets(&self, rev: &str, accepted: &Accepted, others: &[&Anchor]) -> Vec<bool> {
        let older;
        let (committed, file) = match self.head {
            Some((head, text)) if head == rev => (Some(text), Some(self.content)),
            _ => {
                older = revision_text(self.store, rev);
                (older.as_deref(), None)
            }
        };
        // Unlike `anchor_fits`, also for the empty anchors of older versions.
        let fitting = |text: &str, anchor: &Anchor| {
            let (start, end) = usv_range_to_bytes(text, anchor.start, anchor.end)?;
            let fits = text[start..end] == anchor.exact
                && text[..start].ends_with(&anchor.prefix)
                && text[end..].starts_with(&anchor.suffix);
            fits.then_some(start..end)
        };
        let is_only_one = |text: &str, anchor: &Anchor| {
            let in_context = [&*anchor.prefix, &*anchor.exact, &*anchor.suffix].concat();
            occurrences(text, in_context).take(2).count() == 1
        };
        // What is replaced, in the text of `rev`. If it is a deleted line, that must be
        // the whole line there too.
        let replaced = &accepted.replaced;
        let committed_replaced = committed.and_then(|text| {
            let at = fitting(text, accepted.anchor)?;
            let (start, end) = accept_span(text, at.start, at.end, accepted.replacement);
            let is_same = text[start..end] == self.text[replaced.clone()];
            Some(if is_same { start..end } else { at })
        });
        let overlaps = |other: &&Anchor| {
            let in_committed = committed.and_then(|text| fitting(text, other));
            let in_file = file.and_then(|text| {
                let at = fitting(text, other)?;
                let offset = |at| canonical_offset(text, self.text, at);
                Some(offset(at.start)..offset(at.end))
            });
            let in_committed_overlaps = |at: &Range<usize>| {
                let replaced = committed_replaced.as_ref();
                replaced.map(|replaced| ranges_overlap(at, replaced))
            };
            match (in_committed, in_file) {
                (None, None) => false,
                (Some(at), None) => in_committed_overlaps(&at) == Some(true),
                (None, Some(at)) => ranges_overlap(&at, replaced),
                (Some(was), Some(now)) => {
                    // `accepted` may only fit the file. The other one must then be on
                    // the same text in both, and not on similar text that was inserted
                    // where that was.
                    let is_same_text = || match self.file.moved_from_committed(was.clone()) {
                        Some(at) => at == now,
                        None => [committed, file]
                            .iter()
                            .flatten()
                            .all(|text| is_only_one(text, other)),
                    };
                    ranges_overlap(&now, replaced)
                        && in_committed_overlaps(&was).unwrap_or_else(is_same_text)
                }
            }
        };
        others.iter().map(overlaps).collect()
    }

    /// Whether `other` can overlap `accepted`: if not, there is no need to look for it
    /// in the whole text, which takes long for many suggestions. It can if its text is
    /// where the replaced text is, ignoring whitespace, or if its offsets are there.
    fn may_overlap(&self, accepted: &Accepted, other: &Anchor) -> bool {
        let words = |text: &str| -> String { text.nfc().filter(|c| !c.is_whitespace()).collect() };
        let exact = words(&other.exact);
        let Range { start, end } = accepted.replaced;
        // The replaced range can be longer than the anchor, by the rest of the line.
        let anchor = accepted.anchor;
        let anchored = anchor.end.saturating_sub(anchor.start);
        let longer = self.text[start..end]
            .chars()
            .count()
            .saturating_sub(anchored);
        let near = anchor.start.saturating_sub(longer)..anchor.end.saturating_add(longer);
        if exact.is_empty() || (other.start <= near.end && other.end >= near.start) {
            return true;
        }
        // As much text on each side as an overlapping one can have.
        let count = exact.chars().count();
        let mut before = self.text[..start].char_indices().rev();
        let from = before.by_ref().filter(|(_, c)| !c.is_whitespace());
        let from = from.take(count).last().map_or(start, |(at, _)| at);
        let after = self.text[end..].char_indices();
        let to = after.filter(|(_, c)| !c.is_whitespace()).take(count).last();
        let to = to.map_or(end, |(at, c)| end + at + c.len_utf8());
        words(&self.text[from..to]).contains(&exact)
    }

    /// The pending suggestions in `records` whose text overlaps what `accepted`
    /// replaces. One that can't be located for certain isn't included, unless its
    /// offsets say that it overlaps.
    pub(crate) fn overlapping<'r>(
        &self,
        records: &'r [serde_json::Value],
        accepted: &Accepted,
    ) -> Vec<&'r serde_json::Value> {
        // Grouped by revision, to hold the text of only one at a time.
        let mut others: BTreeMap<String, Vec<(&serde_json::Value, Anchor)>> = BTreeMap::new();
        for other in records {
            if other["type"] != "suggestion"
                || other["status"] != "pending"
                || other["id"] == accepted.id
            {
                continue;
            }
            if let Ok(anchor) = serde_json::from_value::<Anchor>(other["anchor"].clone()) {
                if self.may_overlap(accepted, &anchor) {
                    let same_rev = others.entry(anchor.rev.clone()).or_default();
                    same_rev.push((other, anchor));
                }
            }
        }
        let mut overlapping = Vec::new();
        for (rev, others) in others {
            let anchors: Vec<&Anchor> = others.iter().map(|(_, anchor)| anchor).collect();
            let Some(found) = self.locate(&rev, &anchors) else {
                continue;
            };
            let by_offsets = if rev == accepted.anchor.rev && found.iter().any(|at| at.is_err()) {
                self.overlap_by_offsets(&rev, accepted, &anchors)
            } else {
                vec![false; anchors.len()]
            };
            for (((other, _), at), by_offsets) in others.iter().zip(found).zip(by_offsets) {
                let overlaps = match at {
                    Ok(at) => ranges_overlap(&at, &accepted.replaced),
                    Err(_) => by_offsets,
                };
                if overlaps {
                    overlapping.push(*other);
                }
            }
        }
        overlapping
    }
}

/// What applying a suggestion did.
#[derive(Debug, Serialize)]
pub(crate) struct AppliedSuggestion {
    pub(crate) suggestion: SuggestionInfo,
    /// The commit, if one was asked for.
    pub(crate) commit: Option<Commit>,
    /// IDs of the pending suggestions that overlapped it, now `not_applicable`.
    pub(crate) not_applicable: Vec<String>,
    /// The other comments and suggestions that the commit made stale or orphaned
    /// or, without one, that committing this change will.
    pub(crate) anchor_changes: Vec<AnchorChange>,
}

/// What [`span_after_applied`] found in a file that is exactly `HEAD` with
/// suggestions applied to it.
enum AfterApplied {
    At(Range<usize>),
    /// A suggestion was made after another was applied, so it isn't certain which
    /// text it was made on.
    MadeLater,
}

/// The suggestions in `records` that were applied to revision `rev` but, by their
/// records, not committed.
fn applied_since<'a>(
    records: &'a [serde_json::Value],
    rev: &'a serde_json::Value,
) -> impl Iterator<Item = &'a serde_json::Value> {
    records.iter().filter(move |record| {
        record["type"] == "suggestion"
            && record["status"] == "accepted"
            && record["applied_in_rev"].is_null()
            && record["anchor"]["rev"] == *rev
    })
}

/// Where the anchored text of `suggestion` is in `text`, if that is exactly
/// `committed`, the text of `HEAD`, with the suggestions in `records` that were
/// applied to it but not committed. `None` if it isn't: a record doesn't say that
/// the change is still in the file, or, if it was synced, that it ever was.
///
/// [`AfterApplied::MadeLater`] if any of them was made after the first was applied.
/// The editor makes anchors on the working copy but names `HEAD`, so its offsets may
/// be for either, and could fit another copy of the text in `HEAD`. This compares
/// times that synced records may have from other machines, so it assumes that their
/// clocks agree.
///
/// Neither the times nor the offsets are relied on to tell copies apart, though:
/// `None` if the text of any of them, with its context, occurs more than once in
/// `HEAD`, or if that of `suggestion` is now anywhere else in `text`. Also `None` if
/// there is too much to replay, as this runs while the store is locked.
fn span_after_applied(
    committed: &str,
    records: &[serde_json::Value],
    suggestion: &serde_json::Value,
    text: &str,
) -> Option<AfterApplied> {
    let mut applied: Vec<_> = applied_since(records, &suggestion["anchor"]["rev"]).collect();
    // Each one takes time proportional to the length of the text.
    const MAX_STEPS: usize = 100_000_000;
    if applied
        .len()
        .saturating_mul(committed.len().max(applied.len()))
        > MAX_STEPS
    {
        return None;
    }
    // The order matters for deletions: the one that empties a line removes it.
    let instant = |record: &serde_json::Value, field: &str| parse_instant(record[field].as_str()?);
    applied.sort_by_cached_key(|record| instant(record, "applied_at"));
    // A time that can't be read sorts first.
    let first_applied = instant(applied.first()?, "applied_at")?;

    // The spans still to be replaced, and last the suggestion's own.
    let mut spans = Vec::new();
    let mut made_later = false;
    let mut in_context = String::new();
    let mut prefix_len = 0;
    for record in applied.iter().copied().chain([suggestion]) {
        made_later |= instant(record, "created_at")? >= first_applied;
        let anchor: Anchor = serde_json::from_value(record["anchor"].clone()).ok()?;
        let (start, end) = usv_range_to_bytes(committed, anchor.start, anchor.end)?;
        in_context = [&*anchor.prefix, &*anchor.exact, &*anchor.suffix].concat();
        prefix_len = anchor.prefix.len();
        let only = Some(start.checked_sub(prefix_len)?);
        if committed[start..end] != anchor.exact
            || committed.find(&in_context) != only
            || committed.rfind(&in_context) != only
        {
            return None;
        }
        spans.push(start..end);
    }

    let mut replayed = committed.to_string();
    for (i, record) in applied.iter().enumerate() {
        let replacement = record["replacement"].as_str()?;
        let span = spans[i].clone();
        let (start, end) = accept_span(&replayed, span.start, span.end, replacement);
        replayed.replace_range(start..end, replacement);
        for later in &mut spans[i + 1..] {
            if later.start >= end {
                let shift = |at: usize| at - end + start + replacement.len();
                *later = shift(later.start)..shift(later.end);
            } else if later.end > start {
                return None;
            }
        }
    }
    if canon::canonicalize(&replayed) != text {
        return None;
    }
    if made_later {
        return Some(AfterApplied::MadeLater);
    }
    let at = span_in_same_text(&replayed, text, spans.pop()?)?;
    let here = at.start.checked_sub(prefix_len);
    let elsewhere = |found: Option<usize>| found.is_some() && found != here;
    if elsewhere(text.find(&in_context)) || elsewhere(text.rfind(&in_context)) {
        return None;
    }
    Some(AfterApplied::At(at))
}

/// [`moved_span`] for two forms of the same text, which can differ in whitespace,
/// line endings and Unicode form. `None` if it finds another copy, as when lines
/// differ because of a lone `\r`, which only ends a line in canonical text, or if
/// some of the whitespace in `span` isn't there.
fn span_in_same_text(from: &str, to: &str, span: Range<usize>) -> Option<Range<usize>> {
    let words = |text: &str| -> String { text.nfc().filter(|c| !c.is_whitespace()).collect() };
    let at = moved_span(from, to, span.clone())?;
    let same = words(&from[..span.start]) == words(&to[..at.start])
        && reanchor::normalize_ws(&from[span])
            .nfc()
            .eq(reanchor::normalize_ws(&to[at.clone()]).nfc());
    same.then_some(at)
}

/// Where the text at the byte range `span` of `canonical` is in `raw`, the file it
/// is the canonical form of. `None` if `raw` has no such range, as when `span`
/// splits a character that is a single one there.
fn span_in_file(canonical: &str, raw: &str, span: Range<usize>) -> Option<Range<usize>> {
    // Without what would make the words differ, only whitespace does.
    let body = raw.trim_start_matches('\u{FEFF}');
    let bom = raw.len() - body.len();
    let composed: String = body.nfc().collect();
    let at = span_in_same_text(canonical, &composed, span)?;
    if composed == body {
        return Some(at.start + bom..at.end + bom);
    }
    // Both decompose to equally many characters, up to any place in the text.
    let decomposed_len = |c: char| {
        let mut len = 0;
        decompose_canonical(c, |_| len += 1);
        len
    };
    let in_body = |at: usize| {
        let mut left: usize = composed[..at].chars().map(decomposed_len).sum();
        for (i, c) in body.char_indices() {
            if left == 0 {
                return Some(i);
            }
            left = left.checked_sub(decomposed_len(c))?;
        }
        (left == 0).then_some(body.len())
    };
    let (start, end) = (in_body(at.start)?, in_body(at.end)?);
    // Marks on one letter can be in another order.
    let same = body[..start].nfc().eq(composed[..at.start].chars())
        && body[start..end].nfc().eq(composed[at].chars());
    same.then_some(start + bom..end + bom)
}

/// [`span_in_file`] for `replaced`, which is `span` or, if the rest of its line is
/// deleted too, that line. The line can have other whitespace and another line ending
/// in the file, or no line ending.
fn widened_in_file(
    canonical: &str,
    raw: &str,
    span: &Range<usize>,
    replaced: &Range<usize>,
) -> Option<Range<usize>> {
    let mut at = span_in_file(canonical, raw, replaced.start..span.end)?;
    if replaced.end > span.end {
        let rest = &raw[at.end..];
        let line = rest.trim_start_matches(|c: char| c.is_whitespace() && c != '\n' && c != '\r');
        let line_ending = ["\r\n", "\n", "\r"].iter().find(|e| line.starts_with(**e));
        at.end += rest.len() - line.len() + line_ending.map_or(0, |e| e.len());
    }
    Some(at)
}

/// Apply the suggestion with this ID prefix to the working copy, and commit
/// the working copy if `and_commit`, with any other changes in it.
pub(crate) fn apply_suggestion<'a>(
    store: &Store,
    suggestion_id: &str,
    and_commit: bool,
    by: impl Into<By<'a>>,
) -> OpResult<AppliedSuggestion> {
    let mode = if and_commit {
        ApplyMode::CommitAll
    } else {
        ApplyMode::LeaveUncommitted
    };
    apply_suggestion_as(store, suggestion_id, mode, by.into())
}

/// Apply the suggestion with this ID prefix and commit just that. Fails if there
/// are uncommitted changes, which the commit would include, or if `HEAD` isn't
/// `expected_head`, if that is given.
pub(crate) fn accept_suggestion<'a>(
    store: &Store,
    suggestion_id: &str,
    expected_head: Option<&str>,
    by: impl Into<By<'a>>,
) -> OpResult<AppliedSuggestion> {
    let mode = ApplyMode::CommitOnlyThis { expected_head };
    apply_suggestion_as(store, suggestion_id, mode, by.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplyMode<'a> {
    LeaveUncommitted,
    /// Commit all that is in the working copy.
    CommitAll,
    /// Refuse if anything else would be committed, or if `HEAD` is another revision.
    CommitOnlyThis {
        expected_head: Option<&'a str>,
    },
}

fn apply_suggestion_as(
    store: &Store,
    suggestion_id: &str,
    mode: ApplyMode,
    by: By,
) -> OpResult<AppliedSuggestion> {
    let only_this = matches!(mode, ApplyMode::CommitOnlyThis { .. });
    run_write(store, |notices, changed| {
        if mode != ApplyMode::LeaveUncommitted {
            // Fail on a malformed agent name before touching the working copy.
            by.agent.name()?;
        }
        if let ApplyMode::CommitOnlyThis {
            expected_head: Some(expected),
        } = mode
        {
            let head = store.read_head()?.context("no HEAD revision")?;
            check_head(&head, expected)?;
        }
        let (obj, all_comments) = resolve_suggestion_with_comments(store, suggestion_id)?;
        let id = obj.get("id").and_then(|v| v.as_str()).unwrap().to_string();
        let status = obj.get("status").and_then(|v| v.as_str()).unwrap_or("");

        if status != "pending" {
            fail!(
                NotPending,
                "suggestion {} is already {} (not pending)",
                id,
                status
            );
        }

        // Spec §16.2: only apply an ATTACHED suggestion. A STALE one's anchored text
        // has changed or may be other text, and an ORPHANED one's can't be located,
        // so the replacement would land on a different span than it was written for.
        // Such an anchor can still name HEAD, so the rev check below doesn't catch
        // them all.
        match AnchorState::stored(&obj) {
            AnchorState::Stale => fail!(StaleAnchor,
                "cannot apply suggestion {}: its anchor is stale (the text it replaces, or the text around it, has changed since it was made)",
                id
            ),
            AnchorState::Orphaned => fail!(OrphanedAnchor,
                "cannot apply suggestion {}: its anchor is orphaned (the text it replaces can no longer be located)",
                id
            ),
            AnchorState::Attached => {}
        }

        // Verify anchor revision matches HEAD (spec Section 16.2: MUST NOT
        // auto-apply suggestions with stale anchors)
        let anchor = obj
            .get("anchor")
            .context("suggestion missing anchor field")?;
        if let Some(anchor_rev) = anchor.get("rev").and_then(|v| v.as_str()) {
            let head = store.read_head()?.context("no HEAD revision")?;
            if head != anchor_rev {
                fail!(
                    StaleAnchor,
                    "cannot apply suggestion {}: anchor revision {} does not match current HEAD {}",
                    id,
                    anchor_rev,
                    head
                );
            }
        }

        let replacement = obj
            .get("replacement")
            .and_then(|v| v.as_str())
            .context("suggestion missing replacement field")?;
        let field = |name: &str| {
            let value = anchor.get(name).and_then(|v| v.as_str());
            value.unwrap_or("").to_string()
        };
        let offset = |name: &str| anchor.get(name).and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let exact = field("exact");

        let working = store.read_working_copy()?;
        if only_this {
            check_committed(store, &working)?;
        }
        let mut content = working.clone();
        let typed = Anchor {
            rev: field("rev"),
            start: offset("start"),
            end: offset("end"),
            exact: exact.clone(),
            prefix: field("prefix"),
            suffix: field("suffix"),
        };
        let canonical = canon::canonicalize(&working);
        let committed = head_text(store)?;
        let target = AcceptTarget::new(store, &canonical, &working, Some((&typed.rev, &committed)));

        // Find and apply the replacement. `replaced` is what it replaces in the
        // canonical text, to compare with the other suggestions.
        let replaced = if !exact.is_empty() {
            let found = target.file.locate(&typed);
            // Suggestions applied since the commit aren't edits that leave it unclear.
            let mut made_later = false;
            let found = found.or_else(|unsure| {
                match span_after_applied(&committed, &all_comments, &obj, &canonical) {
                    Some(AfterApplied::At(range)) => return Ok(Some(range)),
                    Some(AfterApplied::MadeLater) => made_later = true,
                    None => {}
                }
                Err(unsure)
            });
            let range = match found {
                Ok(Some(range)) => range,
                Ok(None) => fail!(
                    NoMatch,
                    "cannot apply suggestion {}: anchored text \"{}\" not found in working copy",
                    id,
                    exact
                ),
                Err(UnsureAnchor::Repeated) => fail!(
                    Ambiguous,
                    "cannot apply suggestion {}: anchored text \"{}\" is ambiguous (more than one occurrence){}",
                    id,
                    exact,
                    if canonical == committed {
                        ""
                    } else {
                        ", and the working copy has uncommitted changes; commit first, \
                         and check which one the suggestion is on"
                    }
                ),
                Err(UnsureAnchor::Edited) if canonical == committed => fail!(
                    StaleAnchor,
                    "cannot apply suggestion {}: its anchored text \"{}\" is now part of other text, \
                     or was in uncommitted text that is gone; \
                     reject it and suggest again",
                    id,
                    exact
                ),
                Err(UnsureAnchor::Edited) if made_later => fail!(
                    StaleAnchor,
                    "cannot apply suggestion {}: suggestions were made after others were applied, \
                     without a commit in between, so the match for its anchored text \"{}\" may be \
                     other text; commit first, and check which text the suggestion is on",
                    id,
                    exact
                ),
                Err(UnsureAnchor::Edited) => fail!(
                    StaleAnchor,
                    "cannot apply suggestion {}: uncommitted changes affect its anchored text \"{}\", \
                     and the match in the working copy may be other text; {}undo them, \
                     or reject it and suggest again. If it was made on uncommitted text \
                     that is gone, only the latter helps",
                    id,
                    exact,
                    // Not if there are other edits: it could then end up on other text.
                    if applied_since(&all_comments, &anchor["rev"]).next().is_some() {
                        "if they are all from applied suggestions, commit first; otherwise "
                    } else {
                        ""
                    }
                ),
            };
            // A deletion that empties its line removes the line too.
            let (start, end) = accept_span(&canonical, range.start, range.end, replacement);
            let replaced = start..end;
            // Keep the rest of the file as it is, such as its line endings.
            let in_file = widened_in_file(&canonical, &working, &range, &replaced);
            let in_file = in_file.unwrap_or_else(|| {
                content = canonical.clone();
                replaced.clone()
            });
            content.replace_range(in_file, replacement);
            replaced
        } else {
            // Empty exact: use prefix/suffix to locate the insertion point
            let prefix = typed.prefix.as_str();
            let suffix = typed.suffix.as_str();

            if prefix.is_empty() && suffix.is_empty() {
                fail!(NoMatch,
                    "cannot apply suggestion {}: anchor.exact is empty and no prefix/suffix context available",
                    id
                );
            }

            let mut positions: Vec<usize> = Vec::new();
            if !prefix.is_empty() {
                for (pos, _) in content.match_indices(prefix) {
                    let insert_pos = pos + prefix.len();
                    if content[insert_pos..].starts_with(suffix) {
                        positions.push(insert_pos);
                    }
                }
            } else {
                for (pos, _) in content.match_indices(suffix) {
                    positions.push(pos);
                }
            }

            match positions.len() {
                0 => fail!(NoMatch,
                    "cannot apply suggestion {}: empty anchored range not found in working copy",
                    id
                ),
                1 => {
                    content.insert_str(positions[0], replacement);
                    let at = canonical_offset(&working, &canonical, positions[0]);
                    at..at
                }
                n => fail!(Ambiguous,
                    "cannot apply suggestion {}: empty anchored range is ambiguous ({} candidate positions)",
                    id, n
                ),
            }
        };

        let accepted = Accepted {
            id: &id,
            anchor: &typed,
            replacement,
            replaced,
        };
        // Those that this rules out (spec Section 16.2).
        let overlapping = target.overlapping(&all_comments, &accepted);
        // Re-anchoring finds that these have lost their text, but they are done with.
        let is_decided = |change: &AnchorChange| {
            change.id == id || overlapping.iter().any(|other| other["id"] == change.id)
        };

        // Before anything is written, as it fails when no author is configured.
        let (accepter, _, _) = by.register(store, notices)?;

        // Write the modified working copy first
        let message = format!("Apply suggestion {}", id);
        let commit = if only_this {
            let text = canon::canonicalize(&content);
            let commit =
                commit_edited(store, &working, &text, Some(&message), by, notices, changed)?;
            Some(commit)
        } else {
            replace_working_copy(store, Some(&working), &content)?;
            *changed = true;
            None
        };

        // Then update suggestion status (append after write succeeds)
        let now = now_iso8601();
        let mut updated = obj.clone();
        updated["status"] = serde_json::Value::String("accepted".to_string());
        updated["applied_at"] = serde_json::Value::String(now.clone());
        updated["accepted_by"] = serde_json::Value::String(accepter);
        updated["last_modified"] = serde_json::Value::String(crate::time::next_last_modified(
            obj["last_modified"].as_str(),
            &now,
        ));

        let mut commit = if mode == ApplyMode::CommitAll {
            Some(commit_locked(store, Some(&message), by, notices, changed)?)
        } else {
            commit
        };
        let (mut anchor_changes, when) = match &mut commit {
            Some(commit) => (std::mem::take(&mut commit.anchor_changes), ChangeTime::Now),
            None => {
                let edited = canon::canonicalize(&content);
                let texts = [&committed, &canonical, &edited].map(String::as_str);
                let changes = uncommitted_anchor_changes(&all_comments, texts);
                (changes, ChangeTime::NextCommit)
            }
        };
        anchor_changes.retain(|change| !is_decided(change));
        notices.extend(anchor_notices(&anchor_changes, when));
        if let Some(commit) = &commit {
            updated["applied_in_rev"] = serde_json::Value::String(commit.rev_id.clone());
        }

        let json = serde_json::to_string(&updated)?;
        store.append_comment(&json).map_err(|e| match &commit {
            // Applying it again would be wrong, so say how far this got.
            Some(commit) => e.context(format!(
                "committed as {}, but could not mark suggestion {} accepted",
                commit.rev_id, id
            )),
            None => e,
        })?;
        // Also if the suggestion left the text as it was.
        *changed = true;

        let mut not_applicable = Vec::new();
        for other in overlapping {
            let other_id = other["id"].as_str().unwrap_or("");
            let mut invalidated = other.clone();
            invalidated["status"] = serde_json::Value::String("not_applicable".to_string());
            invalidated["last_modified"] = serde_json::Value::String(
                crate::time::next_last_modified(other["last_modified"].as_str(), &now),
            );
            let json = serde_json::to_string(&invalidated)?;
            store.append_comment(&json).with_context(|| {
                let done = match &commit {
                    Some(commit) => format!("committed as {}", commit.rev_id),
                    None => "changed the working copy".to_string(),
                };
                format!(
                    "{done} and marked suggestion {id} accepted, \
                     but could not mark overlapping suggestion {other_id} not applicable"
                )
            })?;
            not_applicable.push(other_id.to_string());
        }

        Ok(AppliedSuggestion {
            suggestion: suggestion_info(store, &updated),
            commit,
            not_applicable,
            anchor_changes,
        })
    })
}

/// Reject the suggestion with this ID prefix.
pub(crate) fn reject_suggestion<'a>(
    store: &Store,
    suggestion_id: &str,
    reason: Option<&str>,
    by: impl Into<By<'a>>,
) -> OpResult<SuggestionInfo> {
    let by = by.into();
    run_write(store, |notices, changed| {
        let obj = resolve_suggestion_id(store, suggestion_id)?;
        let id = obj.get("id").and_then(|v| v.as_str()).unwrap().to_string();
        let status = obj.get("status").and_then(|v| v.as_str()).unwrap_or("");

        if status != "pending" {
            fail!(
                NotPending,
                "suggestion {} is already {} (not pending)",
                id,
                status
            );
        }

        let (rejecter, _, _) = by.register(store, notices)?;
        let now = now_iso8601();
        let mut updated = obj.clone();
        updated["status"] = serde_json::Value::String("rejected".to_string());
        updated["rejected_by"] = serde_json::Value::String(rejecter);
        updated["rejection_reason"] =
            serde_json::json!(objects::normalize_rejection_reason(reason));
        updated["last_modified"] = serde_json::Value::String(crate::time::next_last_modified(
            obj["last_modified"].as_str(),
            &now,
        ));
        let json = serde_json::to_string(&updated)?;
        store.append_comment(&json)?;
        *changed = true;

        Ok(suggestion_info(store, &updated))
    })
}

/// One edit of a batch for [`apply_edits`]: what to replace, given by either
/// `anchor` or `exact`, and what with.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BatchEdit {
    /// The token of a block, as [`read`] gives it.
    #[serde(default)]
    pub(crate) anchor: Option<String>,
    /// Text of the document, matched like [`AnchorTarget::Quote`].
    #[serde(default)]
    pub(crate) exact: Option<String>,
    /// Which match of `exact` is meant (1-based), if there are several.
    #[serde(default)]
    pub(crate) occurrence: Option<usize>,
    /// Empty to delete the text.
    pub(crate) replacement: String,
}

impl BatchEdit {
    /// The bytes of the text to replace. Strict, as for comments: an error
    /// unless the edit names exactly one place.
    fn span(&self, search: &Search) -> Result<Range<usize>> {
        match (&self.anchor, &self.exact) {
            (Some(_), None) if self.occurrence.is_some() => {
                fail!(InvalidInput, "`occurrence` can only be used with `exact`")
            }
            (Some(token), None) => token_span(search, token),
            (None, Some(exact)) => quote_span(search, exact, self.occurrence),
            _ => fail!(InvalidInput, "give either `anchor` or `exact`"),
        }
    }
}

/// An edit of a batch that can't be applied, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct FailedEdit {
    /// Its position in the batch, from 0.
    pub(crate) index: usize,
    pub(crate) kind: ErrorKind,
    pub(crate) message: String,
    /// Where the edit could go instead. The message lists these too.
    pub(crate) candidates: Vec<Candidate>,
}

/// The arguments of [`apply_edits`] besides the edits.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ApplyOptions<'a> {
    /// Fail unless HEAD is this revision (an ID or unique prefix).
    pub(crate) base: Option<&'a str>,
    /// Also fail unless HEAD is this one (a full ID), which the caller found it to be.
    pub(crate) expected_head: Option<&'a str>,
    /// The commit message.
    pub(crate) message: Option<&'a str>,
    /// Change nothing, and return the diff.
    pub(crate) dry_run: bool,
}

/// What a batch of edits did or, in a dry run, would do.
#[derive(Debug, Serialize)]
pub(crate) struct AppliedEdits {
    /// False in a dry run, or if the edits left the text as it was.
    pub(crate) committed: bool,
    /// `HEAD` afterwards: the new revision, if `committed`.
    pub(crate) rev_id: String,
    /// As in [`Commit`]. Only for the CLI's text output.
    #[serde(skip)]
    pub(crate) author: Option<String>,
    /// Where each edit is in the new text, in the order they were given.
    pub(crate) edits: Vec<EditedLines>,
    /// The comments and suggestions that this makes stale or orphaned.
    pub(crate) anchor_changes: Vec<AnchorChange>,
    /// The changes to the text, in a dry run only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) diff: Option<String>,
}

/// The lines of the new text (1-based, inclusive) that a replacement is on. For
/// a deletion, the line that is now where the text was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct EditedLines {
    pub(crate) start_line: usize,
    pub(crate) end_line: usize,
}

/// Apply all `edits` to the text of `HEAD` and commit the result as one
/// revision or, if any of them can't be applied, change nothing. Fails if there
/// are uncommitted changes, which the commit would include.
pub(crate) fn apply_edits<'a>(
    store: &Store,
    edits: &[BatchEdit],
    options: ApplyOptions,
    by: impl Into<By<'a>>,
) -> OpResult<AppliedEdits> {
    let by = by.into();
    run_write(store, |notices, changed| {
        if edits.len() > MAX_EDITS {
            fail!(
                InvalidInput,
                "too many edits: {} (at most {MAX_EDITS})",
                edits.len()
            );
        }
        let head = store
            .read_head()?
            .context("no HEAD revision (run `verso new`)")?;
        if let Some(base) = options.base {
            let base = crate::cli::resolve_rev_id(store, base)
                .map_err(|e| Failure::new(ErrorKind::InvalidInput, format!("base: {e:#}")))?;
            check_head(&head, &base)?;
        }
        if let Some(expected) = options.expected_head {
            check_head(&head, expected)?;
        }

        let working = store.read_working_copy()?;
        let content = head_text(store)?;
        check_text_committed(&working, &content)?;

        // Re-anchoring reads them only once HEAD has moved.
        let comments = store.read_comments()?;

        let spans = resolve_edits(&content, edits)?;
        let (edited, places) = splice_edits(&content, &spans);
        let text = canon::canonicalize(&edited);
        let lines = canonical_lines(&edited, &places);

        // An asset that was changed or added would be committed too.
        let head_assets = store.read_revision(&head)?.assets;
        check_assets_committed(store, &content, &head_assets)?;

        if options.dry_run {
            let mut anchor_changes = Vec::new();
            if text != content {
                // What the commit would fail on or warn about.
                by.check(store, notices)?;
                let (_, warnings) = collect_commit_assets(store, &text, &head_assets)?;
                let warnings = warnings.into_iter();
                notices.extend(warnings.map(|w| Notice::new(NoticeKind::Asset, w)));
                (_, anchor_changes) = reanchored(comments, &text, UNCOMMITTED, notices);
                notices.extend(anchor_notices(&anchor_changes, ChangeTime::DryRun));
            }
            let label = format!("revision/{}", crate::cli::abbreviate(&head));
            return Ok(AppliedEdits {
                committed: false,
                diff: Some(unified_diff(&content, &text, &label, "edited")),
                rev_id: head,
                author: None,
                edits: lines,
                anchor_changes,
            });
        }

        let commit = commit_edited(
            store,
            &working,
            &text,
            options.message,
            by,
            notices,
            changed,
        )?;
        notices.extend(anchor_notices(&commit.anchor_changes, ChangeTime::Now));
        Ok(AppliedEdits {
            committed: commit.committed,
            rev_id: commit.rev_id,
            author: commit.author,
            edits: lines,
            anchor_changes: commit.anchor_changes,
            diff: None,
        })
    })
}

/// Fail unless `head`, read under the lock, is the revision `expected`.
fn check_head(head: &str, expected: &str) -> Result<()> {
    if head != expected {
        fail!(
            HeadMoved,
            "HEAD is no longer {expected}, but {head}; read the document again"
        );
    }
    Ok(())
}

/// Fail if a commit of `working`, the text of the working copy, would change anything.
pub(crate) fn check_committed(store: &Store, working: &str) -> Result<()> {
    let committed = head_text(store)?;
    check_text_committed(working, &committed)?;
    let head = store.read_head()?.context("no HEAD revision")?;
    check_assets_committed(store, &committed, &store.read_revision(&head)?.assets)
}

/// Fail unless `working`, the text of the working copy, is `committed`, that of
/// `HEAD`.
fn check_text_committed(working: &str, committed: &str) -> Result<()> {
    if canon::canonicalize(working) != committed {
        fail!(
            DirtyWorkingCopy,
            "working copy has uncommitted changes; commit or undo them first"
        );
    }
    Ok(())
}

/// Fail if a commit of `content`, the text of `HEAD`, would include an asset that
/// was changed or added since, when they were `head_assets`.
fn check_assets_committed(
    store: &Store,
    content: &str,
    head_assets: &[objects::AssetEntry],
) -> Result<()> {
    let (assets, _) = collect_commit_assets(store, content, head_assets)?;
    let committed = without_dot_segments(head_assets);
    if !assets.iter().map(|asset| &asset.entry).eq(&committed) {
        return Err(uncommitted_assets());
    }
    Ok(())
}

fn uncommitted_assets() -> anyhow::Error {
    let message = "assets have uncommitted changes (see `verso status`); commit or undo them first";
    Failure::new(ErrorKind::DirtyWorkingCopy, message).into()
}

/// The assets to commit with `text`, made by editing `working`. Fails if one that `working`
/// already referred to isn't as in `head_assets`.
///
/// These are the very files that are committed, as they may have changed since the
/// caller checked them. Only the ones that the edits add references to are new.
pub(crate) fn collect_edited_assets(
    store: &Store,
    working: &str,
    text: &str,
    head_assets: &[objects::AssetEntry],
) -> Result<(Vec<PendingAsset>, Vec<String>)> {
    let head_assets = without_dot_segments(head_assets);
    let assets = collect_commit_assets(store, text, &head_assets)?;
    let referenced = references(&canon::canonicalize(working));
    let is_committed = |asset: &PendingAsset| {
        !referenced.contains(&asset.entry.path) || head_assets.contains(&asset.entry)
    };
    if !assets.0.iter().all(is_committed) {
        return Err(uncommitted_assets());
    }
    Ok(assets)
}

/// Commit `text`, made by editing `working`, the text read from the working copy.
/// If that fails, `working` is put back. Within [`run_write`].
///
/// Unlike a commit of what is in the file, this fails if another program
/// changes it meanwhile: the edits weren't made to that text. It also fails if
/// an asset that the text already referred to isn't as in `HEAD`.
fn commit_edited(
    store: &Store,
    working: &str,
    text: &str,
    message: Option<&str>,
    by: By,
    notices: &mut Vec<Notice>,
    changed: &mut bool,
) -> Result<Commit> {
    let head = store.read_head()?;
    let head_assets = match &head {
        Some(head) => store.read_revision(head)?.assets,
        None => Vec::new(),
    };
    let assets = collect_edited_assets(store, working, text, &head_assets)?;

    let wrote = Cell::new(false);
    let write = || {
        wrote.set(replace_working_copy_if_different(store, working, text)?);
        Ok(true)
    };
    let commit = commit_text(store, text, assets, write, message, by, notices, changed);
    if commit.as_ref().is_ok_and(|commit| !commit.committed) {
        // Nothing was written, so nothing has checked this yet.
        #[cfg(test)]
        outside_edit::run(store);
        let path = store.working_copy_path();
        if fs::read(&path).ok().as_deref() != Some(working.as_bytes()) {
            return Err(WorkingCopyChanged { path }.into());
        }
    }
    commit.map_err(|e| {
        if !wrote.get() || !store.read_head().is_ok_and(|now| now == head) {
            return e;
        }
        // Take the edits back out of the file. If another program changed it
        // since, they may be part of its text.
        match replace_working_copy(store, Some(text), working) {
            Ok(()) => e,
            Err(_) => e.context("the edits may still be in the file, uncommitted"),
        }
    })
}

/// The span of `content` that each edit replaces, and its replacement. If some
/// have none, or overlap, the error lists all of those.
fn resolve_edits(content: &str, edits: &[BatchEdit]) -> Result<Vec<(Range<usize>, String)>> {
    let search = Search {
        occurrence_arg: "`occurrence`",
        ..Search::new(content)
    };
    let spans: Vec<Result<Range<usize>>> = edits.iter().map(|edit| edit.span(&search)).collect();
    let mut failed = Vec::new();
    for (index, span) in spans.iter().enumerate() {
        let (kind, message, candidates) = match span {
            Err(e) => match e.downcast_ref::<Failure>() {
                Some(f) => (f.kind, f.message.clone(), f.candidates.clone()),
                None => (ErrorKind::Other, format!("{e:#}"), Vec::new()),
            },
            Ok(span) => {
                let other = (0..).zip(&spans).position(|(i, other)| {
                    i != index
                        && other
                            .as_ref()
                            .is_ok_and(|other| span.start < other.end && other.start < span.end)
                });
                let Some(other) = other else { continue };
                let message = format!("overlaps edits[{other}]");
                (ErrorKind::Overlap, message, Vec::new())
            }
        };
        failed.push(FailedEdit {
            index,
            kind,
            message,
            candidates,
        });
    }
    if !failed.is_empty() {
        return Err(Failure::with_edits(failed, edits.len()).into());
    }
    let spans = spans.into_iter().zip(edits);
    spans
        .map(|(span, edit)| Ok((span?, edit.replacement.clone())))
        .collect()
}

/// Make all `edits`, which don't overlap, to `content`. Returns the new text,
/// not canonicalized but with only LF line breaks, and where in it each replacement is.
///
/// Deletions with only whitespace between them on a line count as one, which
/// includes that whitespace: enough of them would make what follows a code block. One that leaves
/// its line empty takes the line with it, as in [`accept_span`], and one at the
/// end of a line takes the spaces before it.
fn splice_edits(content: &str, edits: &[(Range<usize>, String)]) -> (String, Vec<Range<usize>>) {
    let mut order: Vec<usize> = (0..edits.len()).collect();
    order.sort_by_key(|&i| edits[i].0.start);
    let mut spans: Vec<Range<usize>> = order.iter().map(|&i| edits[i].0.clone()).collect();
    let deletes = |k: usize| edits[order[k]].1.is_empty();

    let mut first = 0;
    while first < spans.len() {
        let mut last = first;
        if deletes(first) {
            // Deletions with at most whitespace between them, on one line.
            while last + 1 < spans.len()
                && deletes(last + 1)
                && content[spans[last].end..spans[last + 1].start]
                    .chars()
                    .all(|c| c.is_whitespace() && c != '\n')
            {
                last += 1;
            }
            let (from, to) = (spans[first].start, spans[last].end);
            let (mut start, mut end) = accept_span(content, from, to, "");
            // Not the whole line if another edit is on what is left of it.
            let previous = first.checked_sub(1).map_or(0, |k| spans[k].end);
            if start < previous || spans.get(last + 1).is_some_and(|next| next.start < end) {
                (start, end) = (from, to);
            }
            if (start, end) == (from, to) && content[to..].starts_with('\n') {
                // Don't leave spaces at the end of the line: two are a line break.
                let before = content[..from].trim_end_matches([' ', '\t']).len();
                start = before.max(previous);
            }
            spans[first].start = start;
            for k in first..last {
                spans[k].end = spans[k + 1].start;
            }
            spans[last].end = end;
        }
        first = last + 1;
    }

    let mut text = String::with_capacity(content.len());
    // Append with LF line breaks, also if a CR and its LF are in two parts.
    let mut after_cr = false;
    let mut push = |text: &mut String, part: &str| {
        let rest = part.strip_prefix('\n').filter(|_| after_cr);
        text.push_str(
            &rest
                .unwrap_or(part)
                .replace("\r\n", "\n")
                .replace('\r', "\n"),
        );
        if !part.is_empty() {
            after_cr = part.ends_with('\r');
        }
    };
    let mut places = vec![0..0; edits.len()];
    let mut copied = 0;
    for (span, &i) in spans.iter().zip(&order) {
        push(&mut text, &content[copied..span.start]);
        let start = text.len();
        push(&mut text, &edits[i].1);
        places[i] = start..text.len();
        copied = span.end;
    }
    push(&mut text, &content[copied..]);
    (text, places)
}

/// The lines that `places` in `text`, which has only LF line breaks, are on
/// once it is canonicalized. That removes blank lines after the second in a row.
fn canonical_lines(text: &str, places: &[Range<usize>]) -> Vec<EditedLines> {
    // For each line of `text`, where it starts, and its number afterwards.
    let mut starts = Vec::new();
    let mut numbers = Vec::new();
    let mut removed = Vec::new();
    let (mut start, mut number, mut breaks) = (0, 1, 0);
    let mut last_number = 1;
    for line in text.split('\n') {
        // Two spaces are a hard line break, which is kept.
        if !line.trim_end().is_empty() || line.ends_with("  ") {
            breaks = 0;
            last_number = number;
        }
        starts.push(start);
        numbers.push(number);
        removed.push(breaks >= 3);
        start += line.len() + 1;
        breaks += 1;
        if breaks <= 3 {
            number += 1;
        }
    }
    let line_of = |byte: usize| starts.partition_point(|&start| start <= byte) - 1;
    places
        .iter()
        .map(|place| {
            // `last_number`, as blank lines at the end are removed.
            let start_line = numbers[line_of(place.start)].min(last_number);
            // A removed line has the number of the one after it, which isn't
            // part of a replacement that ends there.
            let last = line_of(place.start.max(place.end.saturating_sub(1)));
            let end_line = numbers[last] - usize::from(removed[last] && !place.is_empty());
            EditedLines {
                start_line,
                end_line: end_line.min(last_number).max(start_line),
            }
        })
        .collect()
}

/// A unified diff of two texts. Empty if they are the same.
pub(crate) fn unified_diff(old: &str, new: &str, old_label: &str, new_label: &str) -> String {
    similar::TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(old_label, new_label)
        .to_string()
}

/// What [`new_document`] did.
#[derive(Debug, Serialize)]
pub(crate) struct NewDocument {
    /// The `.md` file, as an absolute path.
    pub(crate) path: PathBuf,
    /// The first revision.
    pub(crate) rev_id: String,
    /// Whether the file is new too. False if it was there and is now tracked.
    pub(crate) created: bool,
    /// Who the revision is by, as shown to people.
    pub(crate) author: String,
    /// Another program changed or deleted the file meanwhile, so it isn't as in
    /// the revision. As in [`Commit`].
    #[serde(rename = "modified")]
    pub(crate) changed_meanwhile: bool,
}

/// Create a document. With `text`, `file` must not exist, and gets that text.
/// Without, an existing file keeps its text and is tracked from now on, and a
/// missing one is created empty. `file` may leave out the extension `.md`.
///
/// Never replaces a file or a store. If it fails, it leaves neither behind, nor
/// any directory it made for them.
pub(crate) fn new_document(file: &Path, text: Option<&str>, by: By) -> OpResult<NewDocument> {
    run(|notices| {
        let (dir, stem) = new_document_place(file)?;
        let path = dir.join(format!("{stem}.md"));
        let verso_dir = dir.join(format!(".verso.{stem}"));
        let md_existed = path.symlink_metadata().is_ok();
        if verso_dir.exists() {
            fail!(
                AlreadyExists,
                ".verso.{stem}/ already exists in {}",
                dir.display()
            );
        }
        if text.is_some() && md_existed {
            fail!(AlreadyExists, "{} already exists", path.display());
        }
        let mut made = Made::default();
        let result = init_document(&dir, &stem, text, by, notices, &mut made);
        let (store, rev_id, author, undisturbed) = match result {
            Ok(done) => done,
            Err(e) => {
                let mut remove = |path: &Path, result: std::io::Result<()>| {
                    if let Err(e) = result {
                        if e.kind() != std::io::ErrorKind::NotFound {
                            let path = path.display();
                            let message =
                                format!("could not remove {path}: {e}; delete it before retrying");
                            notices.push(Notice::new(NoticeKind::Leftover, message));
                        }
                    }
                };
                if made.store {
                    remove(&verso_dir, fs::remove_dir_all(&verso_dir));
                }
                // Not if another command's store has taken it over, or another
                // program has written to it.
                if let Some(held) = made.file.filter(|_| !verso_dir.exists()) {
                    if fs::read(&path).is_ok_and(|now| now == held.as_bytes()) {
                        remove(&path, fs::remove_file(&path));
                    }
                }
                // Fails for one that has something in it by now, as it should.
                for dir in made.dirs.iter().rev() {
                    let _ = fs::remove_dir(dir);
                }
                return Err(e);
            }
        };
        record_in_index(&store, notices);
        Ok(NewDocument {
            path,
            rev_id,
            created: made.file.is_some(),
            author,
            changed_meanwhile: !undisturbed,
        })
    })
}

/// What [`new_document`] made so far, to be removed if it fails.
#[derive(Default)]
struct Made {
    /// The directories, outermost first. Not those that were there already.
    dirs: Vec<PathBuf>,
    /// The store. Not one that another command put there.
    store: bool,
    /// The file, with the text that it was last given.
    file: Option<String>,
}

/// `fs::create_dir_all`, adding each directory that this call made to `made`.
fn create_dirs(dir: &Path, made: &mut Vec<PathBuf>) -> Result<()> {
    let missing: Vec<&Path> = dir.ancestors().take_while(|d| !d.exists()).collect();
    for dir in missing.into_iter().rev() {
        #[cfg(test)]
        tests::before_new_dir(dir);
        match fs::create_dir(dir) {
            Ok(()) => made.push(dir.to_path_buf()),
            // Another program was first.
            Err(_) if dir.is_dir() => {}
            Err(e) => {
                return Err(e).with_context(|| format!("failed to create {}", dir.display()));
            }
        }
    }
    Ok(())
}

/// The directory, as an absolute path, and the stem of the document that
/// [`new_document`] is to create at `file`.
fn new_document_place(file: &Path) -> Result<(PathBuf, String)> {
    // It would be the name of the current directory.
    if file.as_os_str().is_empty() {
        fail!(InvalidInput, "the path is empty");
    }
    let file = std::env::current_dir()
        .context("failed to get current directory")?
        .join(file);
    let Some(filename) = file.file_name().and_then(|name| name.to_str()) else {
        fail!(InvalidInput, "invalid filename: {}", file.display());
    };
    if let Some(ext) = Path::new(filename).extension().filter(|ext| *ext != "md") {
        let ext = ext.to_string_lossy();
        fail!(InvalidInput, "unsupported file type: .{ext}");
    }
    // Without `.md`, it is all stem.
    let stem = match filename.strip_suffix(".md") {
        Some(_) => verso_core::store::stem_from_md_filename(filename),
        None => Some(filename).filter(|name| !name.contains('\\')),
    };
    let (Some(stem), Some(dir)) = (stem, file.parent()) else {
        fail!(InvalidInput, "invalid document name: {filename}");
    };
    Ok((without_parent_dirs(dir)?, stem.to_string()))
}

/// The absolute path `dir` without `..`, which would otherwise need the directory
/// before it to exist, or be made.
fn without_parent_dirs(dir: &Path) -> Result<PathBuf> {
    let mut resolved = PathBuf::new();
    for component in dir.components() {
        if component != std::path::Component::ParentDir {
            resolved.push(component);
            continue;
        }
        // Its parent is that of what it points to.
        if resolved.is_symlink() {
            resolved = resolved
                .canonicalize()
                .with_context(|| format!("failed to resolve {}", resolved.display()))?;
        }
        resolved.pop();
    }
    Ok(resolved)
}

/// Make the store of [`new_document`] and its first revision. Returns the store,
/// the revision's ID and author, and whether the file is as recorded.
fn init_document(
    dir: &Path,
    stem: &str,
    text: Option<&str>,
    by: By,
    notices: &mut Vec<Notice>,
    made: &mut Made,
) -> Result<(Store, String, String, bool)> {
    let verso_dir = dir.join(format!(".verso.{stem}"));
    let path = dir.join(format!("{stem}.md"));
    create_dirs(dir, &mut made.dirs)?;
    // `Store::init` would create it too, but could empty one that another program
    // writes just then.
    match fs::File::create_new(&path) {
        Ok(_) => made.file = Some(String::new()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            return Err(e).with_context(|| format!("failed to create {}", path.display()));
        }
    }
    if text.is_some() && made.file.is_none() {
        fail!(AlreadyExists, "{} already exists", path.display());
    }
    let store = Store::init(dir, stem).map_err(|e| {
        // Another command was first.
        if verso_dir.exists() {
            Failure::new(ErrorKind::AlreadyExists, format!("{e:#}")).into()
        } else {
            e
        }
    })?;
    made.store = true;
    #[cfg(test)]
    crate::cli::tests::before_new_locks(&store);
    let guard = store.lock()?;
    // Until it was locked, `unpack --force` could replace it.
    if store.read_head()?.is_some() {
        made.store = false;
        fail!(
            AlreadyExists,
            "{} was just changed by another command",
            verso_dir.display()
        );
    }
    let seen = store.read_working_copy()?;
    if text.is_some() && !seen.is_empty() {
        fail!(
            AlreadyExists,
            "{} was just written by another program",
            path.display()
        );
    }
    let canonical = canon::canonicalize(text.unwrap_or(&seen));
    let content_hash = canon::content_hash(&canonical);
    // By the rules a commit follows (spec §23.3).
    let (pending_assets, warnings) = collect_commit_assets(&store, &canonical, &[])?;
    let warnings = warnings.into_iter();
    notices.extend(warnings.map(|w| Notice::new(NoticeKind::Asset, w)));
    let (contributor, _, email) = by.register(&store, notices)?;
    let contributors = store.read_contributors()?;
    let record = contributors.iter().find(|c| c.id == contributor);
    let author = record.and_then(format_contributor_record).unwrap_or(email);

    write_commit_asset_blobs(&store, &pending_assets)?;
    store.store_object(&content_hash, canonical.as_bytes())?;

    let assets: Vec<_> = pending_assets.into_iter().map(|p| p.entry).collect();
    let message = "Initial revision";
    let rev_id = Revision::compute_id(&[], &contributor, Some(message), &content_hash, &assets);
    store.store_revision(&Revision {
        rev_id: rev_id.clone(),
        parents: vec![],
        contributor,
        message: Some(message.to_string()),
        content_hash,
        assets,
        created_at: now_iso8601(),
        session: None,
    })?;
    let (undisturbed, wrote) = match replace_working_copy_if_different(&store, &seen, &canonical) {
        Ok(wrote) => (true, wrote),
        Err(e) if is_working_copy_changed(&e) => (false, false),
        Err(e) => return Err(e),
    };
    // Text that was there by now is another program's, even if it is the same.
    if wrote && seen.is_empty() && made.file.is_some() {
        made.file = Some(canonical);
    }
    store.write_head(&rev_id)?;
    drop(guard);
    Ok((store, rev_id, author, undisturbed))
}

/// What a commit did.
#[derive(Debug, Serialize)]
pub(crate) struct Commit {
    /// False if there was nothing to commit.
    pub(crate) committed: bool,
    /// `HEAD` afterwards: the new revision, if `committed`.
    pub(crate) rev_id: String,
    pub(crate) message: Option<String>,
    /// Who the new revision is by, as shown to people. `None` if there is none.
    pub(crate) author: Option<String>,
    /// Another program changed or deleted the file during the commit. That
    /// change was kept, uncommitted; the revision holds the text from before it.
    pub(crate) changed_meanwhile: bool,
    /// The comments and suggestions that this made stale or orphaned. Within this
    /// module, whoever makes the commit adds the [`anchor_notices`].
    pub(crate) anchor_changes: Vec<AnchorChange>,
}

/// Commit the working copy.
pub(crate) fn commit(store: &Store, message: Option<&str>, agent: Agent) -> OpResult<Commit> {
    run_write(store, |notices, changed| {
        let commit = commit_locked(store, message, agent.into(), notices, changed)?;
        notices.extend(anchor_notices(&commit.anchor_changes, ChangeTime::Now));
        Ok(commit)
    })
}

/// [`commit`], within [`run_write`].
fn commit_locked(
    store: &Store,
    message: Option<&str>,
    by: By,
    notices: &mut Vec<Notice>,
    changed: &mut bool,
) -> Result<Commit> {
    let content = store.read_working_copy()?;
    let canonical = canon::canonicalize(&content);
    let write = || canonicalize_working_copy(store, &content, &canonical);
    let head = store
        .read_head()?
        .context("no HEAD revision (run `verso new`)")?;
    let assets = collect_commit_assets(store, &canonical, &store.read_revision(&head)?.assets)?;
    commit_text(
        store, &canonical, assets, write, message, by, notices, changed,
    )
}

/// Commit `canonical`, within [`run_write`], with the assets and warnings that
/// [`collect_commit_assets`] returned for it. `write` puts it in the working
/// copy, before anything is stored. It returns false if it left the file alone because
/// another program changed it; if it fails, HEAD stays where it is.
#[allow(clippy::too_many_arguments)]
fn commit_text(
    store: &Store,
    canonical: &str,
    (pending_assets, asset_warnings): (Vec<PendingAsset>, Vec<String>),
    write: impl FnOnce() -> Result<bool>,
    message: Option<&str>,
    by: By,
    notices: &mut Vec<Notice>,
    changed: &mut bool,
) -> Result<Commit> {
    let content_hash = canon::content_hash(canonical);

    let head = store
        .read_head()?
        .context("no HEAD revision (run `verso new`)")?;
    let head_rev = store.read_revision(&head)?;

    let assets: Vec<objects::AssetEntry> = pending_assets.iter().map(|p| p.entry.clone()).collect();
    notices.extend(
        asset_warnings
            .into_iter()
            .map(|w| Notice::new(NoticeKind::Asset, w)),
    );

    // An old revision whose paths only have `.` segments that a new one doesn't
    // have needs no new one.
    let is_unchanged = without_dot_segments(&head_rev.assets) == assets;
    if head_rev.content_hash == content_hash && is_unchanged {
        return Ok(Commit {
            committed: false,
            rev_id: head,
            message: head_rev.message,
            author: None,
            changed_meanwhile: false,
            anchor_changes: Vec::new(),
        });
    }

    let (contributor_id, _, email) = by.register(store, notices)?;
    let contributors = store.read_contributors()?;
    let contributor = contributors.iter().find(|c| c.id == contributor_id);
    let author = contributor.and_then(format_contributor_record);

    // Before anything is stored, so that if this fails no revision is left behind.
    let undisturbed = write()?;
    *changed = true;

    write_commit_asset_blobs(store, &pending_assets)?;
    store.store_object(&content_hash, canonical.as_bytes())?;

    let rev_id = Revision::compute_id(
        std::slice::from_ref(&head),
        &contributor_id,
        message,
        &content_hash,
        &assets,
    );
    let rev = Revision {
        rev_id: rev_id.clone(),
        parents: vec![head.clone()],
        contributor: contributor_id,
        message: message.map(|s| s.to_string()),
        content_hash,
        assets,
        created_at: now_iso8601(),
        session: None,
    };

    store.store_revision(&rev)?;
    store.write_head(&rev_id)?;

    // Re-anchor comments and suggestions to the new revision
    let new_head = (rev_id.as_str(), canonical);
    let anchor_changes = reanchor(store, Some(&head), new_head, notices).with_context(|| {
        format!("committed as {rev_id}, but could not re-anchor comments and suggestions")
    })?;

    Ok(Commit {
        committed: true,
        rev_id,
        message: rev.message,
        author: Some(author.unwrap_or(email)),
        changed_meanwhile: !undisturbed,
        anchor_changes,
    })
}

// ---------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------

/// A blank name means no agent. A malformed one is an error, rather than
/// recording the agent's work as the person's.
pub(crate) fn parse_agent(raw: &OsStr) -> Result<Option<String>> {
    let name = raw.to_str().with_context(|| {
        let message = format!("agent name is not valid UTF-8: {raw:?}");
        Failure::new(ErrorKind::InvalidInput, message)
    })?;
    if name.trim().is_empty() {
        return Ok(None);
    }
    objects::normalize_agent_name(name)
        .map(Some)
        .context(Failure::new(
            ErrorKind::InvalidInput,
            "invalid agent name in --agent or VERSO_AGENT",
        ))
}

/// A contributor record as shown to people: "Name <email>", or
/// "claude for Name <email>" if an agent acted for them. `None` if the record
/// has nothing better to show than its ID.
pub(crate) fn format_contributor_record(c: &Contributor) -> Option<String> {
    let person = match (c.name.as_str(), c.email.as_str()) {
        ("", "") => return None,
        // A person without a name is shown by ID.
        ("", email) => c.agent.as_ref().map(|_| format!("<{email}>"))?,
        (name, "") => name.to_string(),
        (name, email) => format!("{name} <{email}>"),
    };
    Some(match &c.agent {
        Some(agent) => format!("{agent} for {person}"),
        None => person,
    })
}

/// Look up a contributor by ID and return a display string like "Name <email>",
/// or "agent for Name <email>" for an agent.
/// Falls back to inline name/email from the object, then to the raw contributor ID.
pub(crate) fn format_contributor_display(store: &Store, contributor_id: &str) -> String {
    format_contributor_display_with_fallback(store, contributor_id, None, None)
}

/// Look up a contributor by ID, with optional inline name/email fallback from the object itself.
pub(crate) fn format_contributor_display_with_fallback(
    store: &Store,
    contributor_id: &str,
    inline_name: Option<&str>,
    inline_email: Option<&str>,
) -> String {
    let contributors = store.read_contributors().unwrap_or_default();
    contributor_display(&contributors, contributor_id, inline_name, inline_email)
}

/// [`format_contributor_display_with_fallback`] for `contributors` already read.
fn contributor_display(
    contributors: &[Contributor],
    contributor_id: &str,
    inline_name: Option<&str>,
    inline_email: Option<&str>,
) -> String {
    if contributor_id == "verso-merge" {
        return "verso-merge (auto)".to_string();
    }
    if let Some(c) = contributors.iter().find(|c| c.id == contributor_id) {
        if let Some(display) = format_contributor_record(c) {
            return display;
        }
        // Empty name — fall through to inline metadata / raw ID
    }
    // Fall back to inline contributor metadata from the comment/suggestion itself
    let inline_name = inline_name.filter(|s| !s.is_empty());
    let inline_email = inline_email.filter(|s| !s.is_empty());
    match (inline_name, inline_email) {
        (Some(name), Some(email)) => format!("{} <{}>", name, email),
        (Some(name), None) => name.to_string(),
        _ => contributor_id.to_string(),
    }
}

/// Where `resolve_author_identity` found the author identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AuthorSource {
    /// `[author]` in the document's `config.toml`.
    Config,
    /// `VERSO_AUTHOR_NAME` / `VERSO_AUTHOR_EMAIL`.
    Env,
    /// A rule of `[[author_rules]]` in the user config, with its `path` as
    /// written there.
    Rule { path: String },
    /// `[author]` in the user config (`~/.verso/config.toml`).
    UserConfig,
    /// `git config user.name` / `user.email`.
    Git,
}

/// A name and email, and where they were found.
pub(crate) type Identity = (String, String, AuthorSource);

/// Resolve author name and email from config, env vars, or git config.
/// Returns (name, email, source).
fn resolve_author_identity(store: &Store) -> Result<Identity> {
    match find_author_identity(store, store.read_config()?.author)? {
        Some(found) => Ok(found),
        None => fail!(NoAuthor, "author identity not configured (set [author] in this document's Verso config, set VERSO_AUTHOR_NAME and VERSO_AUTHOR_EMAIL, set [author] in ~/.verso/config.toml, or configure git user.name and user.email)"),
    }
}

/// [`resolve_author_identity`], given the `[author]` in the document's config,
/// or `None` if no source has an author. A source with a blank email has none.
/// Writes nothing.
pub(crate) fn find_author_identity(
    store: &Store,
    config_author: Option<verso_core::store::AuthorConfig>,
) -> Result<Option<Identity>> {
    if let Some(a) = config_author {
        return Ok(Some((a.name, a.email, AuthorSource::Config)));
    }
    if let Some(found) = find_verso_identity(store)? {
        return Ok(Some(found));
    }
    // If git can't read its config, that is the same as having no author there.
    Ok(git_identity(&store.root).unwrap_or_default())
}

/// The author that the environment or the user config gives.
fn find_verso_identity(store: &Store) -> Result<Option<Identity>> {
    if let Some(found) = env_identity() {
        return Ok(Some(found));
    }
    let config = crate::cli::load_user_config()?;
    Ok(rule_identity(&config, store).or_else(|| user_identity(config.author)))
}

/// The author that `[[author_rules]]` in the user config gives the document.
/// Warns about rules that can't be used: once, as a server does this for every
/// request.
fn rule_identity(config: &crate::cli::UserConfig, store: &Store) -> Option<Identity> {
    let (found, warnings) = crate::author_rules::find(config, &store.working_copy_path());
    warnings.into_iter().for_each(crate::cli::warn_once);
    found
}

/// The author that the environment gives.
pub(crate) fn env_identity() -> Option<Identity> {
    let env_name = std::env::var("VERSO_AUTHOR_NAME").ok();
    let env_email = std::env::var("VERSO_AUTHOR_EMAIL").ok();
    if let (Some(name), Some(email)) = (env_name, env_email) {
        let email = email.trim();
        if !email.is_empty() {
            return Some((name, email.to_string(), AuthorSource::Env));
        }
    }
    None
}

/// The author that `[author]` in the user config gives.
pub(crate) fn user_identity(author: Option<crate::cli::UserAuthor>) -> Option<Identity> {
    if let Some(a) = author {
        let name = a.name.as_deref().unwrap_or("").trim();
        let email = a.email.as_deref().unwrap_or("").trim();
        if !name.is_empty() && !email.is_empty() {
            return Some((
                name.to_string(),
                email.to_string(),
                AuthorSource::UserConfig,
            ));
        }
    }
    None
}

/// The author in git config, in `dir`, the document's, as its repository may
/// have an identity of its own: an MCP server is started anywhere. `None` also if
/// git can't be run. An error if git fails, such as for an invalid config.
pub(crate) fn git_identity(dir: &Path) -> Result<Option<Identity>> {
    let git = std::process::Command::new("git")
        .args(["config", "-z", "--get-regexp", r"^user\.(name|email)$"])
        .current_dir(dir)
        .output();
    if let Ok(out) = git {
        // 1 is for no such setting.
        if !matches!(out.status.code(), Some(0 | 1)) {
            let problem = String::from_utf8_lossy(&out.stderr);
            bail!("git config failed: {}", printable(problem.trim()));
        }
        let settings = String::from_utf8_lossy(&out.stdout);
        // `<key>\n<value>\0` for each file that has the key, in the order git
        // reads them: the last one applies.
        let get = |key: &str| {
            let mut entries = settings.split('\0').rev();
            let value = entries.find_map(|e| e.strip_prefix(key)?.strip_prefix('\n'));
            value.unwrap_or("").trim().to_string()
        };
        let (name, email) = (get("user.name"), get("user.email"));
        if !name.is_empty() && !email.is_empty() {
            return Ok(Some((name, email, AuthorSource::Git)));
        }
    }

    Ok(None)
}

impl AuthorSource {
    /// The source's name for people, given how to write the paths of the
    /// document's config and the user's.
    pub(crate) fn display(&self, config: &str, user_config: &str) -> String {
        match self {
            AuthorSource::Config => config,
            AuthorSource::Env => "VERSO_AUTHOR_NAME and VERSO_AUTHOR_EMAIL",
            AuthorSource::Rule { path } => {
                let path = printable(path);
                return format!("author_rules \"{path}\" in {user_config}");
            }
            AuthorSource::UserConfig => user_config,
            AuthorSource::Git => "git config",
        }
        .to_string()
    }
}

/// As in the JSON of a document.
impl serde::Serialize for AuthorSource {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            AuthorSource::Config => "document",
            AuthorSource::Env => "environment",
            AuthorSource::Rule { .. } => "author_rule",
            AuthorSource::UserConfig => "user_config",
            AuthorSource::Git => "git",
        })
    }
}

/// Who the next write to a document will be recorded as.
pub(crate) struct NextAuthor {
    /// As in `verso log`, such as "Name <email>".
    pub(crate) display: String,
    pub(crate) source: AuthorSource,
    /// The warning that a write would give about this author, if any.
    pub(crate) warning: Option<Notice>,
}

/// What [`ensure_contributor`] would use, without writing anything.
pub(crate) fn next_author(store: &Store, agent: Agent) -> Result<NextAuthor> {
    let agent = agent.name()?;
    let (name, email, source) = resolve_author_identity(store)?;
    let warning = match source {
        AuthorSource::Config => unusual_author(store, &name, &email),
        _ => None,
    };
    let author = contributor_for(name, email, agent);
    let display = format_contributor_record(&author).unwrap_or(author.email);
    Ok(NextAuthor {
        display,
        source,
        warning,
    })
}

/// Give the warning of [`unusual_author`], once per operation.
fn warn_if_unusual_author(store: &Store, name: &str, email: &str, notices: &mut Vec<Notice>) {
    // Accepting a suggestion registers its author twice.
    if notices.iter().any(|n| n.kind == NoticeKind::Author) {
        return;
    }
    if let Some(notice) = unusual_author(store, name, email) {
        if let Some(show) = AUTHOR_WARNING_SINK.get() {
            show(&notice);
        }
        notices.push(notice);
    }
}

/// A warning if the author saved in the document's config has another email than
/// the one that would be used without it. The store can be a copy of someone
/// else's, from git for example. A rule for the document that gives the saved
/// author confirms it, whatever the environment has. Never fails: the saved
/// author is valid whatever the other sources have.
fn unusual_author(store: &Store, name: &str, email: &str) -> Option<Notice> {
    // The full path, as MCP clients don't show the server's directory.
    let config = store.verso_dir().join("config.toml");
    let config = crate::terminal::printable_path(&config);
    let saved = printable(&format!("{name} <{email}>"));
    // IDs ignore case.
    let is_saved = |other: &str| {
        objects::compute_contributor_id(other) == objects::compute_contributor_id(email)
    };
    let usual = find_verso_identity(store).and_then(|found| match found {
        Some(found) => Ok(Some(found)),
        None => git_identity(&store.root),
    });
    let message = match usual {
        Ok(None) => return None,
        Ok(Some((_, usual, _))) if is_saved(&usual) => return None,
        Ok(Some((usual_name, usual_email, source))) => {
            // Any other source comes after the rules.
            if source == AuthorSource::Env {
                let rule = crate::cli::load_user_config().ok();
                let rule = rule.and_then(|config| rule_identity(&config, store));
                if rule.is_some_and(|(_, email, _)| is_saved(&email)) {
                    return None;
                }
            }
            let user_config = crate::cli::user_config_path().unwrap_or_default();
            let source = source.display("", &crate::terminal::printable_path(&user_config));
            let usual = printable(&format!("{usual_name} <{usual_email}>"));
            let file = store.working_copy_path();
            // The other sources take an author that `set author` doesn't, such
            // as one with a blank name.
            let how = match check_author_to_save(usual_name.trim(), &usual_email) {
                Ok(()) => {
                    let command = set_author_command(&file, usual_name.trim(), &usual_email);
                    format!("run `{command}`")
                }
                Err(_) => set_author_template(&file),
            };
            format!(
                "the author saved in {config} is \"{saved}\", but would otherwise be \"{usual}\" \
                 (from {source}); to change it for this document, {how}"
            )
        }
        Err(e) => format!(
            "the author saved in {config} is \"{saved}\"; could not check whether you \
             normally use another: {e:#}"
        ),
    };
    Some(Notice::new(NoticeKind::Author, message))
}

/// Fail if `name` and `email` shouldn't be saved as an author: the contributor ID
/// in a revision can't be corrected later. This also refuses the placeholders of
/// [`set_author_template`].
pub(crate) fn check_author_to_save(name: &str, email: &str) -> Result<()> {
    if name.is_empty() {
        fail!(InvalidInput, "invalid author: the name is empty");
    }
    if [name, email].iter().any(|text| printable(text) != **text) {
        fail!(
            InvalidInput,
            "invalid author: the name or email has a line break or another control character"
        );
    }
    let is_email = match email.rsplit_once('@') {
        Some((user, host)) => !user.is_empty() && !host.is_empty(),
        None => false,
    };
    if !is_email || email.contains(char::is_whitespace) {
        fail!(
            InvalidInput,
            "invalid author: {email:?} is not an email address"
        );
    }
    Ok(())
}

/// How to set the author of the document at `file`, for the user to fill in. The
/// command fails as it is.
pub(crate) fn set_author_template(file: &Path) -> String {
    let command = set_author_command(file, "Name", "email");
    format!("use `{command}` with the name and email you want")
}

/// The command that makes `name` and `email` the author of the document at
/// `file`, for the user to run.
pub(crate) fn set_author_command(file: &Path, name: &str, email: &str) -> String {
    let quote = |text: &str| crate::cli::quote_for_shell(&printable(text), cfg!(windows));
    // Not `--`, as clap takes no subcommand after it.
    let file = match file.to_string_lossy() {
        path if path.starts_with('-') => format!("./{path}"),
        path => path.into_owned(),
    };
    let author = format!("{name} <{email}>");
    let dashes = if author.starts_with('-') { "-- " } else { "" };
    format!(
        "verso config {} set author {dashes}{}",
        quote(&file),
        quote(&author)
    )
}

/// The notice given when a git-config identity is first saved to a
/// document's config.
fn git_identity_notice(store: &Store, name: &str, email: &str) -> String {
    format!(
        "using identity \"{} <{}>\" from git config for {}; set [author] in .verso.{}/config.toml or VERSO_AUTHOR_NAME/VERSO_AUTHOR_EMAIL to override",
        name,
        email,
        store.working_copy_path().display(),
        store.stem
    )
}

/// Parse an author string in "Name <email>" format into (name, email).
pub(crate) fn parse_author_string(author: &str) -> Result<(String, String)> {
    let author = author.trim();
    // The last one, as a name can have a `<`, but an email can't.
    if let Some(lt) = author.rfind('<') {
        let rest = &author[lt + 1..];
        let gt_rel = rest.find('>').ok_or_else(|| {
            Failure::new(
                ErrorKind::InvalidInput,
                format!(
                    "invalid author format: expected \"Name <email>\", got {:?}",
                    author
                ),
            )
        })?;
        let trailing = rest[gt_rel + 1..].trim();
        if !trailing.is_empty() {
            fail!(
                InvalidInput,
                "invalid author format: unexpected content after '>': {:?}",
                author
            );
        }
        let name = author[..lt].trim().to_string();
        let email = rest[..gt_rel].trim().to_string();
        if name.is_empty() || email.is_empty() {
            fail!(
                InvalidInput,
                "invalid author format: name and email must not be empty, got {:?}",
                author
            );
        }
        Ok((name, email))
    } else {
        fail!(
            InvalidInput,
            "invalid author format: expected \"Name <email>\", got {:?}",
            author
        );
    }
}

/// Resolve author identity, persist to config if not already there,
/// register as contributor, and return (contributor_id, name, email).
///
/// The config only ever holds the person. If an agent is acting for them, the
/// contributor registered and returned is the agent's.
pub(crate) fn ensure_contributor(
    store: &Store,
    agent: Agent,
    notices: &mut Vec<Notice>,
) -> Result<(String, String, String)> {
    // First, so that a malformed name fails before the config is written.
    let agent = agent.name()?;
    // Held until the author is saved, so that one that another command saves
    // meanwhile is used rather than replaced.
    let _guard = match store.read_config()?.author {
        Some(_) => None,
        None => Some(store.lock()?),
    };
    let (name, email, source) = resolve_author_identity(store)?;
    if source != AuthorSource::Config {
        store.set_author(&verso_core::store::AuthorConfig {
            name: name.clone(),
            email: email.clone(),
        })?;
        // Privacy notice: the git identity has been recorded in the
        // document (and published by a later push/share). Shown regardless of
        // --quiet, and even if the command fails later: once saved, later
        // commands read [author] from config and give no notice. Only git gets
        // it: env vars and the user config's [author] are set for verso on
        // purpose, so using them is expected.
        if source == AuthorSource::Git {
            let message = git_identity_notice(store, &name, &email);
            notices.push(Notice::new(NoticeKind::Identity, message));
        }
    } else {
        warn_if_unusual_author(store, &name, &email, notices);
    }
    register_contributor(store, contributor_for(name, email, agent))
}

/// [`ensure_contributor`] for an `author` (`Name <email>`) given for one
/// operation, so without writing them to the config.
fn register_author(store: &Store, author: &str, agent: Agent) -> Result<(String, String, String)> {
    let (name, email) = parse_author_string(author)?;
    register_contributor(store, contributor_for(name, email, agent.name()?))
}

/// Add a contributor to `contributors.jsonl`, or update its record if the
/// name or email changed. An agent keeps the spelling it was first recorded
/// with (`Claude` and `claude` share an ID), unless that is malformed. Returns
/// the ID, name and email.
pub(crate) fn register_contributor(
    store: &Store,
    new: Contributor,
) -> Result<(String, String, String)> {
    let contributors = store.read_contributors()?;
    let known = contributors.iter().find(|c| c.id == new.id);
    let record = match known {
        Some(known) => Contributor {
            agent: known.clone().merged_with(&new).agent,
            ..new
        },
        None => new,
    };
    if known != Some(&record) {
        store.append_contributor(&record)?;
    }
    Ok((record.id, record.name, record.email))
}

// ---------------------------------------------------------------------------
// Assets
// ---------------------------------------------------------------------------

/// Resolve `path` (already lexically validated, so it has no `..` segments)
/// under `store.root`, and verify containment against `path`'s *own*
/// directory rather than against the currently configured `assets_dirs` —
/// that keeps this correct for a HEAD-recorded path even if config changes
/// after the fact (Section 23.1: recorded paths are authoritative). Two
/// checks close both symlink escape routes: the containing directory,
/// canonicalized (which resolves an intermediate symlink such as a
/// symlinked `assets/`), must itself be inside the document root; and the
/// file, canonicalized (which resolves the leaf if it's a symlink itself,
/// e.g. `assets/leak -> ../.verso.<stem>/config.toml`), must be inside that
/// canonicalized containing directory. Returns `None` if the path doesn't
/// exist, isn't a file, or fails either check. Also if it isn't one that a commit
/// may record, before anything looks for it: on Windows, `\\host\x.png` is on
/// another computer. Also if it is one of verso's own files ([`is_verso_file`]).
pub(crate) fn resolve_asset_file(store: &Store, path: &str) -> Option<PathBuf> {
    objects::validate_asset_path(path).ok()?;
    let full_path = store.root.join(path);
    if !full_path.is_file() {
        return None;
    }
    let canonical_root = store.root.canonicalize().ok()?;
    let dir = full_path.parent()?;
    let canonical_dir = dir.canonicalize().ok()?;
    if !canonical_dir.starts_with(&canonical_root) {
        return None;
    }
    let canonical_file = full_path.canonicalize().ok()?;
    if !canonical_file.starts_with(&canonical_dir) || is_verso_file(&store.root, &full_path) {
        return None;
    }
    Some(canonical_file)
}

/// Whether `file`, which is below the directory `root` and may not exist, is one
/// of verso's own: in a folder whose name starts with `.verso`, such as a
/// document's store, or in the state directory, which has the daemon's token.
/// Neither the path as given nor the one after symlinks may be there. No asset is
/// read from such a place or written to it, whatever `assets_dirs` or a revision says.
pub(crate) fn is_verso_file(root: &Path, file: &Path) -> bool {
    let has_verso_name = |file: &Path, root: &Path| {
        file.strip_prefix(root).is_ok_and(|path| {
            path.components()
                .any(|c| ignoring_case(c.as_os_str()).starts_with(".VERSO"))
        })
    };
    let real_file = real_path(file);
    if has_verso_name(file, root) || has_verso_name(&real_file, &real_path(root)) {
        return true;
    }
    let state_dir = crate::home::verso_home_dir().and_then(|dir| std::path::absolute(dir).ok());
    state_dir.is_some_and(|dir| {
        let dir = ignoring_case(real_path(&dir).as_os_str());
        Path::new(&ignoring_case(real_file.as_os_str())).starts_with(dir)
    })
}

/// What a file that verso writes for an asset can end in: the image, video and
/// audio formats that a document can show.
const MEDIA_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "jfif", "gif", "webp", "svg", "avif", "ico", "bmp", "apng", "tif",
    "tiff", "heic", "heif", "jxl", "mp4", "m4v", "webm", "mkv", "mov", "ogv", "mp3", "m4a", "wav",
    "weba", "ogg", "oga", "opus", "flac", "aac",
];

/// Why no file may be written for the asset `path` below the directory `root`, if
/// so (spec §23.9). A revision can come from someone else, and a new
/// `.zshenv` or `x.plist` can run code. So this goes by the path alone, also
/// where the file system reads it differently.
pub(crate) fn why_not_written(root: &Path, path: &str) -> Option<&'static str> {
    if path.contains('\\') {
        return Some("its path has a backslash");
    }
    if path.contains(char::is_control) {
        return Some("its path has a control character");
    }
    let file = root.join(path);
    if is_verso_file(root, &file) {
        return Some("it is one of verso's own files");
    }
    if is_hidden(root, "", path) {
        return Some("it is hidden, or in a hidden folder");
    }
    let extension = path.rsplit_once('.').map_or("", |(_, extension)| extension);
    let is_media = MEDIA_EXTENSIONS
        .iter()
        .any(|media| media.eq_ignore_ascii_case(extension));
    (!is_media).then_some("its name doesn't end like that of an image, video or audio file")
}

/// Whether the file `path` in the folder `dir` of the directory `root` is hidden,
/// or in a hidden folder. `dir` itself doesn't count.
fn is_hidden(root: &Path, dir: &str, path: &str) -> bool {
    // Some file systems ignore characters that aren't seen, and Windows has a
    // second name for `.git`, `GIT~1`.
    let is_hidden = |name: &str| name.trim_start_matches(is_unseen).starts_with('.');
    let dir = root.join(dir);
    let file = dir.join(path);
    let real_folder = real_path(file.parent().unwrap_or(root));
    let below = real_folder
        .strip_prefix(real_path(&dir))
        .or_else(|_| real_folder.strip_prefix(real_path(root)));
    let is_really_hidden = below.is_ok_and(|folder| {
        folder
            .components()
            .any(|c| is_hidden(&c.as_os_str().to_string_lossy()))
    });
    path.split('/').any(is_hidden) || is_really_hidden
}

/// Whether a commit may record new contents for `path`: it is in one of `dirs`, the
/// user's own assets directories, and not hidden there. A hidden file is seldom
/// meant for others, and the reference to it can be someone else's. In a hidden
/// folder that `dirs` names, it is what the user chose.
fn is_recorded(root: &Path, dirs: &[String], path: &str) -> bool {
    fn segments(path: &str) -> Vec<&str> {
        path.split('/')
            .filter(|s| !matches!(*s, "" | "."))
            .collect()
    }
    let path = segments(path);
    dirs.iter().map(|dir| segments(dir)).any(|dir| {
        !dir.is_empty()
            && path.starts_with(&dir)
            && !is_hidden(root, &dir.join("/"), &path[dir.len()..].join("/"))
    })
}

/// Whether `c` is a space, or a character that shows nothing.
fn is_unseen(c: char) -> bool {
    c.is_whitespace()
        || crate::terminal::is_control(c)
        || matches!(c, '\u{ad}' | '\u{180e}' | '\u{200b}'..='\u{200d}'
            | '\u{2060}'..='\u{206f}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}')
}

/// In uppercase, because some file systems also take `ſ` for an `s`.
fn ignoring_case(path: &std::ffi::OsStr) -> String {
    path.to_string_lossy().to_uppercase()
}

/// `path` with symlinks resolved, as far as it exists.
fn real_path(path: &Path) -> PathBuf {
    // What is left of a relative path without its last name.
    if path.as_os_str().is_empty() {
        return real_path(Path::new("."));
    }
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => real_path(parent).join(name),
        _ => path.to_path_buf(),
    }
}

/// Resolve configured `assets_dirs` as paths relative to `store.root`, as
/// [`Scope::new`] takes them. Errors if a configured
/// directory does not resolve to a location under the document root (e.g.
/// an absolute path, which `PathBuf::join` treats as a full replacement
/// rather than a suffix) — `verso validate` exists to catch this ahead of
/// time, but commit/status must not silently skip scanning it instead.
pub(crate) fn assets_dirs_relative(store: &Store) -> Result<Vec<String>> {
    let assets_dirs = store.assets_dirs()?;
    let mut dirs = Vec::new();
    for d in &assets_dirs {
        match d.strip_prefix(&store.root) {
            Ok(rel) => dirs.push(rel.to_string_lossy().replace('\\', "/")),
            Err(_) => bail!(
                "config: assets_dirs entry {:?} does not resolve inside the document root \
                 (run `verso validate` to diagnose)",
                d
            ),
        }
    }
    Ok(dirs)
}

/// An asset entry paired with newly-read file bytes when it was freshly
/// scanned from disk (`None` for an entry carried forward from HEAD because
/// its file is currently missing, or not in the configured `assets_dirs`). Blob
/// writes are deferred until after the caller confirms the commit isn't a
/// no-op, so a `verso commit` that changes nothing does no disk writes.
pub(crate) struct PendingAsset {
    pub(crate) entry: objects::AssetEntry,
    data: Option<Vec<u8>>,
}

/// Which files that the document shows are its assets, given HEAD's.
pub(crate) fn asset_scope(store: &Store, head_assets: &[objects::AssetEntry]) -> Result<Scope> {
    Ok(Scope::new(&assets_dirs_relative(store)?, head_assets))
}

/// Scan `canonical` for asset references and hash each one that exists on
/// disk, returning the new revision's sorted asset list paired with the
/// bytes to write as blobs (call `write_commit_asset_blobs` once the commit
/// is confirmed to proceed), plus any warnings to show the user. Per §23.3 a
/// missing asset SHOULD warn but MUST NOT fail the commit; entries carried
/// over from `head_assets` for still-missing paths are kept.
///
/// What HEAD records stays in scope when `assets_dirs` no longer lists its
/// directory (see [`Scope::new`]). But HEAD can come from someone else, who could
/// name any file of the user in it. So new contents are only recorded for files in
/// the user's own `assets_dirs` ([`is_recorded`]); for others, HEAD's entry stays,
/// with a warning, also if the file can't be read.
pub(crate) fn collect_commit_assets(
    store: &Store,
    canonical: &str,
    head_assets: &[objects::AssetEntry],
) -> Result<(Vec<PendingAsset>, Vec<String>)> {
    let head_assets = &without_dot_segments(head_assets);
    let scope = asset_scope(store, head_assets)?;
    let dirs = assets_dirs_relative(store)?;

    let refs = references(canonical);
    let head_by_path: std::collections::HashMap<&str, &objects::AssetEntry> =
        head_assets.iter().map(|a| (a.path.as_str(), a)).collect();

    let mut assets = Vec::new();
    let mut warnings: Vec<String> = refs
        .refused_within(&scope)
        .map(|path| format!("skipping invalid asset path: {}", printable(path)))
        .collect();
    let mut tracked = HashSet::new();
    let mut history = History::new(store)?;
    for (path, _) in refs.within(&scope) {
        tracked.insert(path);
        let head_entry = head_by_path.get(path).copied();
        let kept = head_entry.map(|entry| PendingAsset {
            entry: entry.clone(),
            data: None,
        });
        match resolve_asset_file(store, path) {
            Some(full_path) => {
                if !is_recorded(&store.root, &dirs, path) {
                    if head_entry.is_none_or(|head| is_other_file(&full_path, head)) {
                        warnings.push(kept_asset_warning(&store.root, path));
                    }
                    assets.extend(kept);
                    continue;
                }
                let data = fs::read(&full_path)
                    .with_context(|| format!("failed to read asset: {}", printable(path)))?;
                let (hash, size) = objects::compute_asset_hash(&data);
                if head_entry.is_none_or(|head| head.hash != hash) {
                    if head_entry.is_some() && history.is_left_behind(path, &hash) {
                        warnings.push(format!(
                            "'{}' has the contents of an earlier revision, and verso doesn't \
                             update this file, so those of the last revision stay recorded\n  to \
                             record the old contents, save the file under another name and change \
                             the reference",
                            printable(path)
                        ));
                        assets.extend(kept);
                        continue;
                    }
                    if let Some(why) = why_not_written(&store.root, path) {
                        warnings.push(format!(
                            "'{}' is recorded, but verso won't write the file for others, \
                             because {why}",
                            printable(path)
                        ));
                    }
                }
                assets.push(PendingAsset {
                    entry: objects::AssetEntry {
                        path: path.to_string(),
                        hash,
                        size,
                    },
                    data: Some(data),
                });
            }
            None => {
                let problem = if is_verso_file(&store.root, &store.root.join(path)) {
                    "asset not read, because it is one of verso's own files"
                } else {
                    "referenced asset not found on disk"
                };
                warnings.push(format!("{problem}: {}", printable(path)));
                assets.extend(kept);
            }
        }
    }

    // An image in a tracked directory was recorded, or got its own warning,
    // in the loop above.
    let images = refs.iter().filter(|(_, reference)| reference.is_image);
    for (path, _) in images.filter(|(path, _)| !tracked.contains(path)) {
        // A path with no directory component (an image next to the document
        // itself) has no assets_dirs entry to suggest, so it is out of
        // scope for this warning rather than silently dropped for another
        // reason — see spec §23.3.
        let Some((dir, _)) = path.rsplit_once('/') else {
            continue;
        };
        // A nonexistent file gets the missing-asset warning above instead
        // (only for tracked paths); an untracked, nonexistent file gets
        // neither, since "not in a tracked directory" is the wrong
        // complaint for a broken reference.
        if resolve_asset_file(store, path).is_none() {
            continue;
        }
        let mut warning = format!(
            "image '{}' is not in a tracked assets directory",
            printable(path)
        );
        // The reference can be someone else's, to a file such as `.ssh/id_rsa`.
        if !is_hidden(&store.root, "", path) {
            let dir = printable(dir);
            warning += &format!("\n  add \"{dir}\" to [document] assets_dirs to track it");
        }
        warnings.push(warning);
    }

    assets.sort_by(|a, b| a.entry.path.cmp(&b.entry.path));
    Ok((assets, warnings))
}

/// What `HEAD` and its ancestors record for each path, read as far as needed.
struct History<'a> {
    store: &'a Store,
    /// Revisions still to read, the nearest to `HEAD` first.
    queue: VecDeque<String>,
    known: HashSet<String>,
    /// Paths and hashes of the assets in those read so far.
    recorded: HashSet<(String, String)>,
    /// Whether one couldn't be read.
    is_incomplete: bool,
}

impl<'a> History<'a> {
    fn new(store: &'a Store) -> Result<Self> {
        let queue: VecDeque<String> = store.read_head()?.into_iter().collect();
        Ok(History {
            store,
            known: queue.iter().cloned().collect(),
            queue,
            recorded: HashSet::new(),
            is_incomplete: false,
        })
    }

    /// Whether the file of an asset, which has contents with this `hash` and not
    /// HEAD's, is one that verso didn't update when HEAD moved. It then has what an
    /// earlier revision has at this path, and committing that would undo someone
    /// else's change.
    fn is_left_behind(&mut self, path: &str, hash: &str) -> bool {
        if why_not_written(&self.store.root, path).is_none() {
            return false;
        }
        let asset = (path.to_string(), hash.to_string());
        while !self.recorded.contains(&asset) {
            let Some(id) = self.queue.pop_front() else {
                if self.is_incomplete {
                    crate::cli::warn_once(
                        "part of the document's history is missing, so an older version of an \
                         asset file can pass for a change"
                            .to_string(),
                    );
                }
                return false;
            };
            let Ok(rev) = self.store.read_revision(&id) else {
                self.is_incomplete = true;
                continue;
            };
            let entries = without_dot_segments(&rev.assets).into_iter();
            self.recorded.extend(entries.map(|e| (e.path, e.hash)));
            for parent in rev.parents {
                if self.known.insert(parent.clone()) {
                    self.queue.push_back(parent);
                }
            }
        }
        true
    }
}

/// Whether `file` has other contents than `entry`. False if it can't be read.
fn is_other_file(file: &Path, entry: &objects::AssetEntry) -> bool {
    // First by size: HEAD can name any file, and it can be a large one.
    fs::metadata(file).is_ok_and(|meta| meta.len() != entry.size)
        || fs::read(file).is_ok_and(|data| objects::compute_asset_hash(&data).0 != entry.hash)
}

/// The warning for a new or changed file that [`is_recorded`] says no to.
fn kept_asset_warning(root: &Path, path: &str) -> String {
    // Without a hint: to add `.ssh` to `assets_dirs` would be a bad idea.
    if is_hidden(root, "", path) {
        return format!(
            "'{}' is hidden, or in a hidden folder, so its contents on disk are not recorded",
            printable(path)
        );
    }
    let hint = match path.rsplit_once('/') {
        Some((dir, _)) => format!("add \"{}\" to [document] assets_dirs", printable(dir)),
        None => "move it to an assets directory".to_string(),
    };
    format!(
        "'{}' differs from the last revision, but is not in a tracked assets directory, so its \
         new contents are not recorded\n  if everyone with this document may have them, {hint}",
        printable(path)
    )
}

/// Write blobs for any freshly-read asset bytes. Called only once a commit
/// is confirmed to not be a no-op, so a no-op `verso commit` does no writes.
pub(crate) fn write_commit_asset_blobs(store: &Store, assets: &[PendingAsset]) -> Result<()> {
    for asset in assets {
        let Some(data) = &asset.data else {
            continue;
        };
        store.store_asset_blob(&asset.entry.hash, data)?;
    }
    Ok(())
}

/// Working-copy asset state relative to the head revision's own asset list (§23.7).
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct AssetStatus {
    pub(crate) new: Vec<String>,
    pub(crate) modified: Vec<String>,
    pub(crate) dereferenced: Vec<String>,
    pub(crate) missing: Vec<String>,
    /// New or with other contents than in HEAD, but a commit wouldn't record it.
    pub(crate) not_recorded: Vec<String>,
}

impl AssetStatus {
    /// Whether a commit would record an asset list other than `HEAD`'s. A
    /// missing asset doesn't count: a commit keeps its entry, if it has one. Nor
    /// does one in `not_recorded`.
    fn has_changes(&self) -> bool {
        !(self.new.is_empty() && self.modified.is_empty() && self.dereferenced.is_empty())
    }
}

/// Classify working-copy asset references against the head revision's own
/// asset list, per §23.7. Never scans `assets_dirs` for pre-existing files
/// beyond what the Markdown references — multiple documents commonly share
/// an assets directory, so a directory listing would misattribute files.
pub(crate) fn asset_status(
    store: &Store,
    canonical: &str,
    head_assets: &[objects::AssetEntry],
) -> Result<AssetStatus> {
    // Whether an entry in HEAD's list is de-referenced doesn't depend on
    // `assets_dirs`. It is only modified if a commit would record the change.
    let head_assets = &without_dot_segments(head_assets);
    let scope = asset_scope(store, head_assets)?;
    let dirs = assets_dirs_relative(store)?;
    let refs = references(canonical);
    let head_paths: HashSet<&str> = head_assets.iter().map(|a| a.path.as_str()).collect();

    let mut status = AssetStatus::default();
    let mut history = History::new(store)?;

    // HEAD's own entries: de-referenced and modified are independent checks,
    // so a path that is both no longer referenced *and* changed on disk is
    // reported in both categories.
    for entry in head_assets {
        if !refs.contains(&entry.path) {
            status.dereferenced.push(entry.path.clone());
        }
        match resolve_asset_file(store, &entry.path) {
            Some(full_path) => {
                let list = if !is_recorded(&store.root, &dirs, &entry.path) {
                    is_other_file(&full_path, entry).then_some(&mut status.not_recorded)
                } else {
                    let data = fs::read(&full_path).with_context(|| {
                        format!("failed to read asset: {}", printable(&entry.path))
                    })?;
                    let (hash, _) = objects::compute_asset_hash(&data);
                    if hash == entry.hash {
                        None
                    } else if history.is_left_behind(&entry.path, &hash) {
                        Some(&mut status.not_recorded)
                    } else {
                        Some(&mut status.modified)
                    }
                };
                if let Some(list) = list {
                    list.push(entry.path.clone());
                }
            }
            None => {
                // "missing" requires still being referenced (§23.7); an
                // absent asset that's no longer referenced is simply
                // de-referenced, already recorded above.
                if refs.contains(&entry.path) {
                    status.missing.push(entry.path.clone());
                }
            }
        }
    }

    // Candidates not yet in HEAD's list: new (on disk) or missing (not).
    for (path, _) in refs.within(&scope) {
        if head_paths.contains(path) {
            continue;
        }
        let list = if resolve_asset_file(store, path).is_none() {
            &mut status.missing
        } else if is_recorded(&store.root, &dirs, path) {
            &mut status.new
        } else {
            &mut status.not_recorded
        };
        list.push(path.to_string());
    }

    status.new.sort();
    status.modified.sort();
    status.dereferenced.sort();
    status.missing.sort();
    status.not_recorded.sort();

    Ok(status)
}

// ---------------------------------------------------------------------------
// Working copy
// ---------------------------------------------------------------------------

/// Replace the working copy with `content` if it still holds `seen`, the text
/// it was read as (see [`Store::replace_working_copy`]). Every write to the
/// working copy goes through here, before HEAD moves.
pub(crate) fn replace_working_copy(store: &Store, seen: Option<&str>, content: &str) -> Result<()> {
    #[cfg(test)]
    outside_edit::run(store);
    store.replace_working_copy(seen, content)
}

/// [`replace_working_copy`], returning false if the file already held `content`
/// because another program had just written the same.
fn replace_working_copy_if_different(store: &Store, seen: &str, content: &str) -> Result<bool> {
    #[cfg(test)]
    outside_edit::run(store);
    let held = fs::read(store.working_copy_path()).ok();
    store.replace_working_copy(Some(seen), content)?;
    Ok(held.as_deref() != Some(content.as_bytes()))
}

/// Whether `e` says another program changed the working copy meanwhile.
pub(crate) fn is_working_copy_changed(e: &anyhow::Error) -> bool {
    e.is::<verso_core::store::WorkingCopyChanged>()
}

/// Whether `e` says that there are uncommitted changes, as [`check_committed`] does.
pub(crate) fn is_dirty_working_copy(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Failure>()
        .is_some_and(|failure| failure.kind == ErrorKind::DirtyWorkingCopy)
}

/// Bring the working copy, read as `seen`, to `canonical`, the text of the
/// revision being recorded from it. If another program changed the file
/// meanwhile its text stays, as an uncommitted edit on top of that revision,
/// and this returns false.
pub(crate) fn canonicalize_working_copy(
    store: &Store,
    seen: &str,
    canonical: &str,
) -> Result<bool> {
    match replace_working_copy(store, Some(seen), canonical) {
        Ok(()) => Ok(true),
        Err(e) if is_working_copy_changed(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------
// Anchors
// ---------------------------------------------------------------------------

/// A comment or suggestion that a change to the text makes stale or orphaned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AnchorChange {
    pub(crate) id: String,
    /// `comment` or `suggestion`.
    #[serde(rename = "type")]
    pub(crate) obj_type: String,
    pub(crate) old_state: AnchorState,
    pub(crate) new_state: AnchorState,
    /// The text it was on when it was last attached.
    pub(crate) exact: String,
}

/// When the anchors change that [`anchor_notices`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChangeTime {
    Now,
    /// If the edits are made.
    DryRun,
    /// The text has changed, but isn't committed.
    NextCommit,
}

/// How many comments and suggestions a warning names.
const MAX_NAMED_ANCHORS: usize = 5;

/// Warnings that name the comments and suggestions in `changes`: one for the stale,
/// one for the orphaned.
pub(crate) fn anchor_notices(changes: &[AnchorChange], when: ChangeTime) -> Vec<Notice> {
    let are = match when {
        ChangeTime::Now => "are",
        ChangeTime::DryRun => "would be",
        ChangeTime::NextCommit => "will, once this is committed, be",
    };
    let kinds = [
        (
            AnchorState::Stale,
            "STALE (the text or its surroundings changed, review recommended)",
        ),
        (
            AnchorState::Orphaned,
            "ORPHANED (text removed or unrecoverable)",
        ),
    ];
    let mut notices = Vec::new();
    for (state, description) in kinds {
        let changes: Vec<_> = changes.iter().filter(|c| c.new_state == state).collect();
        if changes.is_empty() {
            continue;
        }
        let mut message = format!("{} anchor(s) {are} {description}:", changes.len());
        for change in changes.iter().take(MAX_NAMED_ANCHORS) {
            message.push_str(&format!(
                "\n  {} {} on \"{}\"",
                change.obj_type,
                printable(&change.id),
                escape_for_display(&change.exact, 60)
            ));
        }
        if changes.len() > MAX_NAMED_ANCHORS {
            let more = changes.len() - MAX_NAMED_ANCHORS;
            message.push_str(&format!("\n  and {more} more"));
        }
        notices.push(Notice::new(NoticeKind::Anchor, message));
    }
    notices
}

/// Re-anchor all active comments and pending suggestions to `head`, whose text is `content`,
/// through the revisions on the way from `old_head`, the HEAD before, if there was one (spec
/// §14.10). It can be `head`, if records came from another copy. Those are followed from the
/// revision that they are for ([`Store::read_unfollowed`]). Returns those that became stale or
/// orphaned, for [`anchor_notices`].
pub(crate) fn reanchor(
    store: &Store,
    old_head: Option<&str>,
    (head, content): (&str, &str),
    notices: &mut Vec<Notice>,
) -> Result<Vec<AnchorChange>> {
    // So that no other process adds to what is cleared at the end.
    let _guard = store.lock()?;
    let new = store.read_unfollowed()?;
    let (records, changes) = reanchored_by(store.read_comments()?, notices, |comments| {
        let is_new = |record: &serde_json::Value| {
            let id = record["id"].as_str();
            id.is_none_or(|id| new.contains(id))
        };
        let parents = |id: &str| Some(store.read_revision(id).ok()?.parents);
        let text = |id: &str| {
            let rev = store.read_revision(id).ok()?;
            String::from_utf8(store.read_object(&rev.content_hash).ok()?).ok()
        };
        follow(comments, old_head, is_new, (head, content), parents, text)
    });
    for record in &records {
        store.append_comment(&to_storage_json(record))?;
    }
    store.clear_unfollowed()?;
    Ok(changes)
}

/// In place of a revision ID, to re-anchor to text that isn't committed.
const UNCOMMITTED: &str = "uncommitted";

/// The most text to search for a forecast: the number of open annotations times the
/// bytes of the text. Up to this, all are re-anchored, so the forecast is what the commit
/// will do. Above it, those that are [`Untouched`] are left out, and it can miss some.
const MAX_FORECAST_SEARCH: usize = 50_000_000;

/// What committing `edited` will make stale or orphaned. If `before`, the text
/// that was edited, isn't `committed`, what its changes do is left out.
fn uncommitted_anchor_changes(
    comments: &[serde_json::Value],
    texts: [&str; 3],
) -> Vec<AnchorChange> {
    forecast_anchor_changes(comments, texts, MAX_FORECAST_SEARCH)
}

fn forecast_anchor_changes(
    comments: &[serde_json::Value],
    [committed, before, edited]: [&str; 3],
    max_search: usize,
) -> Vec<AnchorChange> {
    let is_open = |obj: &&serde_json::Value| {
        let is_open = obj["status"] == "active" || obj["status"] == "pending";
        // Nothing is worse than orphaned.
        is_open && !obj["anchor"].is_null() && AnchorState::stored(obj) < AnchorState::Orphaned
    };
    let mut near: Vec<serde_json::Value> = comments.iter().filter(is_open).cloned().collect();
    if near.len().saturating_mul(edited.len()) > max_search {
        let untouched = Untouched::new(committed, before, edited);
        near.retain(|obj| !untouched.has(obj));
    }
    // The commit will warn about malformed anchors.
    let changes_in = |comments, text| reanchored(comments, text, UNCOMMITTED, &mut Vec::new()).1;
    let mut changes = changes_in(near, edited);
    if before != committed && !changes.is_empty() {
        let is_changed = |obj: &&serde_json::Value| changes.iter().any(|c| obj["id"] == c.id);
        let changed = comments.iter().filter(is_changed).cloned().collect();
        let earlier = changes_in(changed, before);
        for change in &mut changes {
            if let Some(earlier) = earlier.iter().find(|c| c.id == change.id) {
                change.old_state = earlier.new_state;
            }
        }
        changes.retain(|change| change.new_state > change.old_state);
    }
    changes
}

/// The parts of a text that an edit left alone. Re-anchoring looks for each anchor in
/// the whole text, which takes long for many of them in a large document. For these, it
/// should find the same text again, but this only predicts that: it doesn't follow all of
/// the rules of re-anchoring. So it is only for a forecast above [`MAX_FORECAST_SEARCH`].
struct Untouched {
    /// The text of `HEAD`, which the offsets are for.
    committed: Vec<char>,
    /// The part of it that was changed before the edit.
    changed_before: Option<Range<usize>>,
    /// The text before the edit.
    text: Vec<char>,
    /// The part of it that the edit changed.
    changed: Option<Range<usize>>,
    /// The text after the edit.
    edited: Vec<char>,
}

impl Untouched {
    fn new(committed: &str, before: &str, edited: &str) -> Self {
        let [committed, text, edited] =
            [committed, before, edited].map(|text| text.chars().collect::<Vec<char>>());
        Untouched {
            changed_before: changed_part(&committed, &text),
            changed: changed_part(&text, &edited),
            committed,
            text,
            edited,
        }
    }

    /// Whether the text that `obj` is on is there, with all of the stored text around it.
    /// False if in doubt, such as in a table, where other rows and cells count too, or if
    /// the edit moved the same words to where `obj` was: re-anchoring looks there first.
    fn has(&self, obj: &serde_json::Value) -> bool {
        let Ok(anchor) = Anchor::deserialize(&obj["anchor"]) else {
            return false;
        };
        let stored = [&*anchor.prefix, &*anchor.exact, &*anchor.suffix].concat();
        if anchor.exact.is_empty() || stored.contains('|') {
            return false;
        }
        let stored: Vec<char> = stored.chars().collect();
        let prefix = anchor.prefix.chars().count();
        let exact = &stored[prefix..stored.len() - anchor.suffix.chars().count()];
        let at_old_offset = self.edited.get(anchor.start..);
        let is_at_old_offset = at_old_offset.is_some_and(|text| text.starts_with(exact));
        let Some(start) = anchor.start.checked_sub(prefix) else {
            return false;
        };
        let Some(end) = start.checked_add(stored.len()) else {
            return false;
        };
        if self.committed.get(start..end) != Some(&stored[..]) {
            return false;
        }
        // Where it is after the changes that were made before the edit, and after the edit.
        let (exact, all) = (prefix..prefix + exact.len(), stored.len());
        let moved = |start: usize, from: &[char], changed, to: &[char]| {
            let (exact, all) = (start + exact.start..start + exact.end, start..start + all);
            let read_from = all.start.min(read_before(from, exact.start));
            let read_to = all.end.max(read_after(from, exact.end));
            let changed: &Option<Range<usize>> = changed;
            let Some(changed) = changed else {
                return Some(start);
            };
            // Not right next to the change either: that could extend a word.
            if read_to < changed.start {
                Some(start)
            } else if read_from > changed.end {
                Some(to.len() - (from.len() - start))
            } else {
                None
            }
        };
        let now = moved(start, &self.committed, &self.changed_before, &self.text)
            .and_then(|start| moved(start, &self.text, &self.changed, &self.edited));
        now.is_some_and(|now| !is_at_old_offset || now + prefix == anchor.start)
    }
}

/// From where on the text before `at` counts for an anchor that begins there. If it
/// begins its block, or may, that is the line before: it can make them one block. If
/// one of the two is indented, all lines above say whether that is code.
fn read_before(text: &[char], at: usize) -> usize {
    let is_break = |c: &char| *c == '\n';
    // Re-anchoring takes no more than this for markers.
    let from = at.saturating_sub(65);
    let is_indented = |line: &[char]| {
        let markers = line.iter().take_while(|c| **c == '>' || c.is_whitespace());
        markers.clone().count() >= 4 || markers.clone().any(|c| *c == '\t')
    };
    let begin = match text[from..at].iter().rposition(is_break) {
        Some(i) => from + i + 1,
        None if from == 0 => 0,
        None => return at,
    };
    if !may_be_markers(&text[begin..at]) {
        return at;
    }
    let above = &text[..begin.saturating_sub(1)];
    let above_begin = above.iter().rposition(is_break).map_or(0, |i| i + 1);
    if is_indented(&above[above_begin..]) || is_indented(&text[begin..]) {
        return 0;
    }
    above_begin
}

/// The same for the text after `at`, where an anchor ends.
fn read_after(text: &[char], at: usize) -> usize {
    let is_break = |c: &char| *c == '\n';
    let line = &text[at..];
    match line.iter().position(|c| is_break(c) || c.is_alphanumeric()) {
        Some(i) if is_break(&line[i]) => {
            let next = line[i + 1..].iter().position(is_break);
            next.map_or(text.len(), |len| at + i + 1 + len)
        }
        Some(_) => at,
        None => text.len(),
    }
}

/// The part of `old` that isn't the same in `new`, between what both begin and end with.
/// `None` if they are the same.
fn changed_part(old: &[char], new: &[char]) -> Option<Range<usize>> {
    if old == new {
        return None;
    }
    let same = |(a, b): &(&char, &char)| a == b;
    let start = old.iter().zip(new).take_while(same).count();
    let rest = old[start..].iter().rev().zip(new[start..].iter().rev());
    Some(start..old.len() - rest.take_while(same).count())
}

/// Whether `line`, from where a line begins, may have only markers: of quotes, headings,
/// list items with their number and checkbox, and `[label]:`. True if in doubt.
fn may_be_markers(line: &[char]) -> bool {
    let mut rest = line;
    while let Some(c) = rest.first() {
        let len = if *c == '[' {
            let close = rest.iter().position(|&c| c == ']');
            close.map_or(rest.len(), |i| i + 1)
        } else if c.is_ascii_digit() {
            let digits = rest.iter().take_while(|c| c.is_ascii_digit()).count();
            if !matches!(rest.get(digits), None | Some('.' | ')')) {
                return false;
            }
            digits
        } else if c.is_alphanumeric() {
            return false;
        } else {
            1
        };
        rest = &rest[len..];
    }
    true
}

/// `comments` re-anchored to `content`: the records to append, and what became
/// stale or orphaned. Writes nothing.
fn reanchored(
    comments: Vec<serde_json::Value>,
    content: &str,
    rev_id: &str,
    notices: &mut Vec<Notice>,
) -> (Vec<serde_json::Value>, Vec<AnchorChange>) {
    reanchored_by(comments, notices, |comments| {
        reanchor::reanchor_all_comments(comments, content, rev_id)
    })
}

/// [`reanchored`], with `update` to give the records that change, and their new states.
fn reanchored_by(
    mut comments: Vec<serde_json::Value>,
    notices: &mut Vec<Notice>,
    update: impl FnOnce(&[serde_json::Value]) -> Vec<(serde_json::Value, reanchor::AnchorState)>,
) -> (Vec<serde_json::Value>, Vec<AnchorChange>) {
    // `verso_core` skips these too, but reports them on stderr, where
    // that can block while the store is locked.
    comments.retain(|obj| {
        let open = obj["type"] == "comment" && obj["status"] == "active"
            || obj["type"] == "suggestion" && obj["status"] == "pending";
        let Some(anchor) = obj.get("anchor").filter(|a| open && !a.is_null()) else {
            return true;
        };
        let Err(e) = Anchor::deserialize(anchor) else {
            return true;
        };
        let field = |name: &str| obj[name].as_str().unwrap_or("?");
        let message = format!(
            "skipping malformed anchor on {} ({}): {e}",
            field("type"),
            field("id")
        );
        notices.push(Notice::new(NoticeKind::MalformedAnchor, message));
        false
    });
    let updates = update(&comments);

    let old_states: HashMap<&str, AnchorState> = comments
        .iter()
        .filter_map(|obj| Some((obj["id"].as_str()?, AnchorState::stored(obj))))
        .collect();
    let mut changes = Vec::new();
    for (updated, _) in &updates {
        let id = updated["id"].as_str().unwrap_or("?");
        let old_state = old_states.get(id).copied();
        let old_state = old_state.unwrap_or(AnchorState::Attached);
        let new_state = AnchorState::stored(updated);
        if new_state > old_state {
            changes.push(AnchorChange {
                id: id.to_string(),
                obj_type: text(updated, "type").unwrap_or_default(),
                old_state,
                new_state,
                exact: text(&updated["anchor"], "exact").unwrap_or_default(),
            });
        }
    }
    let records = updates.into_iter().map(|(updated, _)| updated).collect();
    (records, changes)
}

/// What a comment or suggestion is about.
#[derive(Debug, Clone)]
pub(crate) enum AnchorTarget {
    /// A whole line (1-based), from `--line`.
    Line(usize),
    /// The block with this token, from `--anchor`. See [`blocks::resolve`].
    Token(String),
    /// The span matching `text`, from `--quote`. `occurrence` (1-based, from
    /// `--occurrence`) picks one when the text occurs more than once; without
    /// it the text must be unique.
    Quote {
        text: String,
        occurrence: Option<usize>,
    },
}

/// Read the HEAD revision ID and its canonical content, refusing if the working
/// copy differs: anchor offsets must refer to the stored revision.
fn read_clean_head(store: &Store) -> Result<(String, String)> {
    let head = store.read_head()?.context("no HEAD revision")?;
    let wc_content = canon::canonicalize(&store.read_working_copy()?);

    let head_rev = store.read_revision(&head)?;
    let head_raw = store.read_object(&head_rev.content_hash)?;
    let head_content = String::from_utf8(head_raw)?;

    if wc_content != head_content {
        fail!(
            DirtyWorkingCopy,
            "working copy has uncommitted changes; commit before adding anchored comments"
        );
    }
    Ok((head, head_content))
}

/// Build an anchor for the non-empty byte range `span` of `content`. It may cross
/// block boundaries (like cross-block UI selections), but must start and end inside
/// non-blank lines.
fn anchor_for_span(rev: &str, content: &str, span: Range<usize>) -> Result<Anchor> {
    if span.is_empty() {
        bail!("anchor span is empty");
    }
    // A line's LF belongs to that line.
    let is_blank_at = |at: usize| {
        let start = content[..at].rfind('\n').map_or(0, |i| i + 1);
        let line = content[start..].split('\n').next().unwrap_or("");
        line.trim().is_empty()
    };
    let text = &content[span.clone()];
    let last = text.char_indices().next_back().map_or(0, |(at, _)| at);
    if is_blank_at(span.start) || is_blank_at(span.start + last) {
        fail!(
            InvalidInput,
            "anchor must start and end inside a non-blank line"
        );
    }
    let start = content[..span.start].chars().count();
    let end = start + text.chars().count();
    Ok(build_anchor(content, rev, start, end))
}

/// The anchor of a new comment, which needs a clean working copy.
pub(crate) fn comment_anchor(store: &Store, target: &AnchorTarget) -> Result<Anchor> {
    let (head, content) = read_clean_head(store)?;
    resolve_target(&head, &content, target)
}

/// The anchor of a new suggestion. The working copy may have changes, which
/// are ignored.
fn suggestion_anchor(store: &Store, target: &AnchorTarget) -> Result<Anchor> {
    let head = store
        .read_head()?
        .context("no HEAD revision (run `verso new`)")?;
    let head_rev = store.read_revision(&head)?;
    let content = String::from_utf8(store.read_object(&head_rev.content_hash)?)?;

    let anchor = match resolve_target(&head, &content, target) {
        Ok(anchor) => anchor,
        Err(e) => {
            if let AnchorTarget::Token(token) = target {
                // `verso read` gives the tokens of the working copy.
                // Without a readable one, the first error still holds.
                let working = store.read_working_copy().unwrap_or_default();
                let working = canon::canonicalize(&working);
                if let Ok(block) = blocks::resolve(&working, token) {
                    let message = format!(
                        "the token {token} is for uncommitted text, and suggestions are made \
                         on HEAD; commit first"
                    );
                    return Err(not_found(
                        ErrorKind::DirtyWorkingCopy,
                        message,
                        &Search::new(&content),
                        block.text(&working),
                    ));
                }
            }
            return Err(e);
        }
    };

    // A fence line renders as nothing: the browser has no text to mark, and
    // deleting or rewriting it changes where the code block ends.
    let before = content.chars().take(anchor.start);
    let first = before.filter(|c| *c == '\n').count();
    let last = first + anchor.exact.matches('\n').count();
    let fences = fence_delimiter_lines(&content);
    if let Some(line) = fences.iter().find(|line| (first..=last).contains(line)) {
        fail!(
            InvalidInput,
            "line {} is a code fence delimiter; suggest changes to the code inside the block instead",
            line + 1
        );
    }
    Ok(anchor)
}

/// The anchor for `target` in `content`, the text of revision `rev`. An error
/// unless `target` names exactly one place: nothing is ever guessed.
fn resolve_target(rev: &str, content: &str, target: &AnchorTarget) -> Result<Anchor> {
    let bytes = match target {
        AnchorTarget::Line(line) => line_span(content, *line)?,
        AnchorTarget::Token(token) => token_span(&Search::new(content), token)?,
        AnchorTarget::Quote { text, occurrence } => {
            quote_span(&Search::new(content), text, *occurrence)?
        }
    };
    anchor_for_span(rev, content, bytes)
}

fn line_span(content: &str, line: usize) -> Result<Range<usize>> {
    if line == 0 {
        fail!(InvalidInput, "line number must be 1 or greater");
    }
    let lines: Vec<&str> = content.lines().collect();
    let Some(text) = lines.get(line - 1) else {
        fail!(
            InvalidInput,
            "line {} is out of range (document has {} lines)",
            line,
            lines.len()
        );
    };
    // It would give a zero-length anchor (exact = "", end == start), which spec
    // §4.2 forbids: the browser has nothing to mark and `verso serve` can't
    // locate it to accept a suggestion.
    if text.trim().is_empty() {
        fail!(
            InvalidInput,
            "line {} is blank; use a neighboring line with text instead",
            line
        );
    }
    let start = lines[..line - 1].iter().map(|l| l.len() + 1).sum();
    Ok(start..start + text.len())
}

fn token_span(search: &Search, token: &str) -> Result<Range<usize>> {
    let content = search.content;
    // `resolve` splits the text again, so only use it for a token that isn't a
    // block's present one, but may be from before other blocks changed.
    if let Some(block) = search.blocks().iter().find(|block| block.token == token) {
        return Ok(block.bytes.clone());
    }
    let hash = token.split('.').next().unwrap_or_default();
    let error = if search.hashes().iter().any(|h| h.starts_with(hash)) {
        match blocks::resolve(content, token) {
            Ok(block) => return Ok(block.bytes),
            Err(error) => error,
        }
    } else {
        let token = token.to_string();
        TokenError::NoSuchBlock { token }
    };
    let retry = "run `verso read --anchors` for current tokens";
    Err(match error {
        TokenError::NoSuchBlock { .. } => {
            Failure::new(ErrorKind::NoMatch, format!("{error} in HEAD; {retry}"))
        }
        TokenError::CountChanged { .. } => {
            let identical = search
                .blocks()
                .iter()
                .zip(search.hashes())
                .filter(|(_, h)| h.starts_with(hash))
                .take(MAX_MATCHES)
                .map(|(block, _)| Candidate::block(block, content))
                .collect();
            let message = format!("{error} in HEAD; {retry}:");
            Failure::with_blocks(ErrorKind::Ambiguous, message, identical)
        }
    }
    .into())
}

/// Normalize quoted text the way `canon::canonicalize` normalizes content
/// (line endings, trailing whitespace before each LF, collapsing 3+ blank
/// lines, NFC), skipping only the trailing-newline-at-EOF step.
/// Whitespace at the very end of the quote is kept: it is not before a line
/// ending, so it may legitimately match mid-line spaces.
pub(crate) fn canonicalize_quote(quote: &str) -> String {
    canonicalize_quote_with(quote, true)
}

/// `strip_bom = false` keeps leading U+FEFF as ordinary content, for quotes
/// that really do start with one (HEAD is canonical, so it only matches if
/// HEAD has U+FEFF there too).
fn canonicalize_quote_with(quote: &str, strip_bom: bool) -> String {
    let s = if strip_bom {
        quote.trim_start_matches('\u{FEFF}')
    } else {
        quote
    };
    let s = s.replace("\r\n", "\n").replace('\r', "\n");
    let segments: Vec<&str> = s.split('\n').collect();
    let last = segments.len() - 1;
    let normalized: Vec<String> = segments
        .iter()
        .enumerate()
        .map(|(i, seg)| {
            if i == last {
                seg.to_string()
            } else if seg.len() - seg.trim_end_matches(' ').len() >= 2 {
                format!("{}  ", seg.trim_end())
            } else {
                seg.trim_end().to_string()
            }
        })
        .collect();
    let joined = normalized.join("\n");

    // Collapse runs of 3+ blank lines to 2, as canonicalization does
    let mut collapsed = String::with_capacity(joined.len());
    let mut newlines = 0usize;
    for ch in joined.chars() {
        newlines = if ch == '\n' { newlines + 1 } else { 0 };
        if newlines <= 3 {
            collapsed.push(ch);
        }
    }
    collapsed.nfc().collect()
}

/// Show a quote in an error message: escaped like a Rust string literal so
/// line breaks are visible, and shortened if long.
fn display_quote(quote: &str) -> String {
    format!("\"{}\"", escape_for_display(quote, 60))
}

/// The first `max` USVs of `s`, with line breaks, tabs, quotes and control
/// characters escaped, and "…" appended if anything was cut. Shared by the
/// error header and the candidate list so both show a quote the same way.
fn escape_for_display(s: &str, max: usize) -> String {
    let mut out: String = s
        .chars()
        .take(max)
        .collect::<String>()
        .escape_debug()
        .collect();
    if s.chars().nth(max).is_some() {
        out.push('…');
    }
    out
}

/// The match of a quote at `bytes` of `content`, in brackets, with up to 24 USVs
/// of same-line context on either side.
fn describe_quote_match(content: &str, bytes: Range<usize>) -> String {
    const CONTEXT: usize = 24;
    let at = bytes.start;
    let line_start = content[..at].rfind('\n').map_or(0, |i| i + 1);
    let match_end = bytes.end;
    let line_end = content[match_end..]
        .find('\n')
        .map_or(content.len(), |i| match_end + i);

    let before: Vec<char> = content[line_start..at].chars().collect();
    let before_cut = before.len().saturating_sub(CONTEXT);
    let before_text: String = before[before_cut..]
        .iter()
        .collect::<String>()
        .escape_debug()
        .collect();
    let after: Vec<char> = content[match_end..line_end].chars().collect();
    let after_text: String = after
        .iter()
        .take(CONTEXT)
        .collect::<String>()
        .escape_debug()
        .collect();

    let exact = escape_for_display(&content[bytes], 60);
    format!(
        "{}{}[{}]{}{}",
        if before_cut > 0 { "…" } else { "" },
        before_text,
        exact,
        after_text,
        if after.len() > CONTEXT { "…" } else { "" },
    )
}

/// The text of `HEAD` that the targets of one operation are looked for in, and
/// what looking for several of them shares.
struct Search<'a> {
    content: &'a str,
    /// The blocks of `content`, once they are needed.
    blocks: OnceCell<Vec<Block>>,
    /// The hash of each block's text, which tokens start with.
    hashes: OnceCell<Vec<String>>,
    /// How messages name the argument that picks an occurrence.
    occurrence_arg: &'a str,
    /// How much more work [`closest_blocks`] may do, in steps. It bounds how
    /// long a batch of quotes that aren't there takes, under the store lock.
    steps: Cell<usize>,
}

impl<'a> Search<'a> {
    fn new(content: &'a str) -> Self {
        Search {
            content,
            blocks: OnceCell::new(),
            hashes: OnceCell::new(),
            occurrence_arg: "--occurrence",
            steps: Cell::new(300_000_000),
        }
    }

    fn blocks(&self) -> &[Block] {
        self.blocks.get_or_init(|| blocks::split(self.content))
    }

    fn hashes(&self) -> &[String] {
        self.hashes.get_or_init(|| {
            let hash = |block: &Block| canon::content_hash(block.text(self.content));
            self.blocks().iter().map(hash).collect()
        })
    }
}

fn validate_quote(quote: &str, occurrence: Option<usize>, occurrence_arg: &str) -> Result<()> {
    if quote.trim().is_empty() {
        fail!(InvalidInput, "quoted text is empty");
    }
    if quote.starts_with('\n') || quote.ends_with('\n') {
        fail!(
            InvalidInput,
            "quoted text must not start or end with a line break"
        );
    }
    if occurrence == Some(0) {
        fail!(InvalidInput, "{occurrence_arg} is 1-based; 0 is not valid");
    }
    Ok(())
}

/// The most matches of an ambiguous target to list.
const MAX_MATCHES: usize = 20;

/// The span of the text matching `quote` after canonicalization or, if there
/// is none, differing from it only in whitespace. `occurrence` (1-based) picks
/// one match when there are several; without it, the match must be unique.
fn quote_span(search: &Search, quote: &str, occurrence: Option<usize>) -> Result<Range<usize>> {
    let Search {
        content,
        occurrence_arg,
        ..
    } = *search;
    // Leading U+FEFF in a quote is a copied document BOM (§3.1 strips it),
    // unless HEAD really contains it as interior content: prefer the exact
    // text and fall back to the BOM-stripped quote only when it is absent.
    let raw_quote = canonicalize_quote_with(quote, false);
    let quote = if content.contains(&raw_quote) {
        raw_quote
    } else {
        canonicalize_quote(quote)
    };
    validate_quote(&quote, occurrence, occurrence_arg)?;

    // Count every occurrence, including overlapping ones, so an ambiguous
    // quote is never silently resolved to the first match.
    let mut matches: Vec<Range<usize>> = verso_core::edit::occurrences(content, &quote)
        .map(|(at, _)| at..at + quote.len())
        .collect();
    let mut how = "";
    if matches.is_empty() {
        how = ", ignoring differences in whitespace";
        matches = reanchor::find_ws_insensitive_matches(content, &quote);
        for bytes in &mut matches {
            // A space at the edge of the quote can match line breaks, which
            // aren't part of what was meant. Other spaces are.
            let text = &content[bytes.clone()];
            let (from_text, to_text) = (text.trim_start(), text.trim_end());
            if text[..text.len() - from_text.len()].contains('\n') {
                bytes.start = bytes.end - from_text.len();
            }
            if text[to_text.len()..].contains('\n') {
                bytes.end -= text.len() - to_text.len();
            }
        }
    }

    let shown = display_quote(&quote);
    match (matches.as_slice(), occurrence) {
        ([], _) => {
            let message = format!("quoted text {shown} not found in HEAD");
            let kind = ErrorKind::NoMatch;
            Err(not_found(kind, message, search, &quote))
        }
        ([only], None) => Ok(only.clone()),
        (_, Some(n)) if n <= matches.len() => Ok(matches[n - 1].clone()),
        (_, Some(n)) => fail!(
            InvalidInput,
            "{} {} is out of range: quoted text {} matches {} {} in HEAD{}",
            occurrence_arg,
            n,
            shown,
            matches.len(),
            if matches.len() == 1 {
                "place"
            } else {
                "places"
            },
            how
        ),
        (_, None) => {
            let blocks = search.blocks();
            let candidates: Vec<Candidate> = matches
                .iter()
                .take(MAX_MATCHES)
                .enumerate()
                .map(|(i, bytes)| Candidate {
                    occurrence: Some(i + 1),
                    token: blocks
                        .iter()
                        .find(|block| block.bytes.contains(&bytes.start))
                        .map(|block| block.token.clone()),
                    line: content[..bytes.start].matches('\n').count() + 1,
                    text: describe_quote_match(content, bytes.clone()),
                })
                .collect();
            let mut message = format!(
                "quoted text {} matches {} places in HEAD{}; pass {} N to pick one, \
                 or use a longer quote:",
                shown,
                matches.len(),
                how,
                occurrence_arg
            );
            for (
                i,
                Candidate {
                    token, line, text, ..
                },
            ) in candidates.iter().enumerate()
            {
                let token = token.as_ref().map(|token| format!("[{token}] "));
                let token = token.unwrap_or_default();
                message.push_str(&format!("\n  {}. {token}line {line}: {text}", i + 1));
            }
            if matches.len() > MAX_MATCHES {
                message.push_str(&format!(
                    "\n  … and {} more (use a longer quote to narrow it down)",
                    matches.len() - MAX_MATCHES
                ));
            }
            Err(Failure {
                candidates,
                ..Failure::new(ErrorKind::Ambiguous, message)
            }
            .into())
        }
    }
}

/// The error `message`, with the blocks closest to `text`.
fn not_found(kind: ErrorKind, mut message: String, search: &Search, text: &str) -> anyhow::Error {
    let closest = closest_blocks(search, text);
    if !closest.is_empty() {
        message.push_str("; the closest text is:");
    }
    Failure::with_blocks(kind, message, closest).into()
}

/// Up to 5 blocks of the text searched that `text`, which isn't in it, may be about,
/// closest first. They are only for an error to show, never to anchor to.
/// Takes the work it does from `search.steps`, and finds none once that is used up.
fn closest_blocks(search: &Search, text: &str) -> Vec<Candidate> {
    const MAX_CLOSEST: usize = 5;
    // How much of `text` to compare, in characters. That takes time proportional
    // to it and to the length of `content`, so it is less for a long document.
    const MAX_COMPARED: usize = 600;
    const MIN_COMPARED: usize = 60;
    const MAX_STEPS: usize = 100_000_000;
    const MAX_PIECE: usize = 200;
    // How much of `text` to look at in the first place.
    const MAX_TEXT: usize = 20_000;
    // Roughly what preparing the text for comparing takes, per byte.
    const SETUP_STEPS: usize = 20;
    let Search { content, steps, .. } = search;
    if steps.get() == 0 {
        return Vec::new();
    }
    let take = |n: usize| steps.set(steps.get().saturating_sub(n * content.len()));
    take(SETUP_STEPS);
    let text = match text.char_indices().nth(MAX_TEXT) {
        Some((end, _)) => &text[..end],
        None => text,
    };

    let blocks = search.blocks();
    let folded: Vec<Vec<char>> = blocks
        .iter()
        .map(|block| fold_for_search(block.text(content)).chars().collect())
        .collect();

    // Compare block by block, as `text` may span several. Those that are there
    // unchanged aren't the reason that it wasn't found, unless all are.
    let mut pieces: Vec<String> = blocks::split(text)
        .iter()
        .map(|piece| reanchor::normalize_ws(piece.text(text)))
        .collect();
    let present: Vec<String> = blocks
        .iter()
        .map(|block| reanchor::normalize_ws(block.text(content)))
        .collect();
    let whole: HashSet<&str> = present.iter().map(String::as_str).collect();
    // Without line breaks of their own, no piece matches across two blocks.
    let present_text = present.join("\n");
    // Searching for parts of blocks takes time for each. The first and the last
    // piece may be parts, and seldom any other, so a few searches will do.
    let mut searches = 50;
    let changed: Vec<String> = pieces
        .iter()
        .filter(|piece| {
            if whole.contains(piece.as_str()) {
                return false;
            }
            searches -= i32::from(searches > 0);
            searches == 0 || !present_text.contains(piece.as_str())
        })
        .cloned()
        .collect();
    if !changed.is_empty() {
        pieces = changed;
    }
    if pieces.is_empty() {
        pieces.push(text.trim().to_string());
    }

    let mut scores = vec![0.0_f64; blocks.len()];
    let mut left = (MAX_STEPS / content.len().max(1)).clamp(MIN_COMPARED, MAX_COMPARED);
    for piece in pieces {
        let piece: Vec<char> = fold_for_search(&piece)
            .chars()
            .take(MAX_PIECE.min(left))
            .collect();
        left -= piece.len();
        take(piece.len());
        if piece.is_empty() {
            break;
        }
        for (block, score) in folded.iter().zip(&mut scores) {
            *score = score.max(closeness(&piece, block));
        }
    }

    let mut ranked: Vec<(&Block, f64)> = blocks
        .iter()
        .zip(scores)
        .filter(|(_, score)| *score > 0.0)
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    ranked
        .into_iter()
        .take(MAX_CLOSEST)
        .map(|(block, _)| Candidate::block(block, content))
        .collect()
}

/// How much of `piece` is in `block`, allowing for edits: 1 if all of it is, and
/// 0 if they aren't alike. When `block` is the shorter one, it is looked for in
/// `piece` instead.
fn closeness(piece: &[char], block: &[char]) -> f64 {
    let (short, long) = if piece.len() <= block.len() {
        (piece, block)
    } else {
        (block, piece)
    };
    let kept = (short.len() - edits_to_find(short, long)) as f64;
    let score = kept / piece.len() as f64;
    if kept < 0.6 * short.len() as f64 || score < 0.25 {
        return 0.0;
    }
    score
}

/// The fewest characters to insert, delete or replace in `needle` for it to
/// occur in `text`.
fn edits_to_find(needle: &[char], text: &[char]) -> usize {
    // For each start of `needle`, the edits for it to end where we are in `text`.
    let mut edits: Vec<usize> = (0..=needle.len()).collect();
    let mut fewest = needle.len();
    for c in text {
        let mut diagonal = 0;
        for (i, n) in needle.iter().enumerate() {
            let replaced = diagonal + usize::from(n != c);
            diagonal = edits[i + 1];
            edits[i + 1] = replaced.min(diagonal + 1).min(edits[i] + 1);
        }
        fewest = fewest.min(edits[needle.len()]);
    }
    fewest
}

/// Indices (0-based, as from `str::lines`) of the lines that open or close
/// a fenced code block. The document is parsed as Markdown, so fence-like
/// lines inside HTML blocks, other code blocks, block quotes, and list items
/// are classified as the renderer sees them. Within a fenced block, every
/// line that holds none of the block's code is a delimiter: the opening line
/// and, if the block is closed, the closing line.
pub(crate) fn fence_delimiter_lines(content: &str) -> Vec<usize> {
    use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(content.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let line_of = |byte: usize| line_starts.partition_point(|&s| s <= byte) - 1;

    // Match the UI's renderer (remark-gfm, remark-frontmatter with yaml and
    // toml), not verso-core's anchor parser. The options that change which
    // lines are fences: footnotes (a definition's indented body can hold a
    // fenced block) and metadata blocks (frontmatter isn't Markdown).
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_FOOTNOTES);
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_GFM);
    opts.insert(Options::ENABLE_YAML_STYLE_METADATA_BLOCKS);
    opts.insert(Options::ENABLE_PLUSES_DELIMITED_METADATA_BLOCKS);

    let mut out = Vec::new();
    // The open fenced block: its line span, and the lines holding code.
    let mut block: Option<(usize, usize, std::collections::HashSet<usize>)> = None;
    for (event, range) in Parser::new_ext(content, opts).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_))) => {
                let last = line_of(range.end.saturating_sub(1).max(range.start));
                block = Some((line_of(range.start), last, Default::default()));
            }
            Event::Text(_) if !range.is_empty() => {
                if let Some((_, _, code)) = block.as_mut() {
                    code.extend(line_of(range.start)..=line_of(range.end - 1));
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((first, last, code)) = block.take() {
                    out.extend((first..=last).filter(|l| !code.contains(l)));
                }
            }
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Lookups
// ---------------------------------------------------------------------------

/// Find a comment by exact or unique-prefix ID match.
fn resolve_comment_by_id<'a>(
    comments: &'a [serde_json::Value],
    comment_id: &str,
) -> Result<&'a serde_json::Value> {
    let matches: Vec<&serde_json::Value> = comments
        .iter()
        .filter(|c| {
            is_type(c, "comment")
                && c.get("id")
                    .and_then(|v| v.as_str())
                    .map(|id| id == comment_id || id.starts_with(comment_id))
                    .unwrap_or(false)
        })
        .collect();

    match matches.len() {
        0 => fail!(NoMatch, "no comment found matching: {}", comment_id),
        1 => Ok(matches[0]),
        _ => fail!(
            Ambiguous,
            "ambiguous comment ID: {} (matches {} comments)",
            comment_id,
            matches.len()
        ),
    }
}

/// Resolve a suggestion ID prefix, returning both the match and all comments
/// (so callers can reuse the loaded comments for overlap checks, etc.).
fn resolve_suggestion_with_comments(
    store: &Store,
    prefix: &str,
) -> Result<(serde_json::Value, Vec<serde_json::Value>)> {
    if prefix.len() < 8 {
        fail!(
            InvalidInput,
            "suggestion ID prefix too short (minimum 8 characters)"
        );
    }

    let comments = store.read_comments()?;
    let mut matches: Vec<serde_json::Value> = Vec::new();

    for obj in &comments {
        if obj.get("type").and_then(|v| v.as_str()) != Some("suggestion") {
            continue;
        }
        if let Some(id) = obj.get("id").and_then(|v| v.as_str()) {
            if id.starts_with(prefix) {
                matches.push(obj.clone());
            }
        }
    }

    match matches.len() {
        0 => fail!(NoMatch, "unknown suggestion: {}", prefix),
        1 => Ok((matches.into_iter().next().unwrap(), comments)),
        _ => {
            let ids: Vec<String> = matches
                .iter()
                .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(String::from))
                .collect();
            fail!(
                Ambiguous,
                "ambiguous suggestion prefix: {} (matches: {})",
                prefix,
                ids.join(", ")
            )
        }
    }
}

/// Resolve a suggestion ID prefix to the full suggestion object.
pub(crate) fn resolve_suggestion_id(store: &Store, prefix: &str) -> Result<serde_json::Value> {
    resolve_suggestion_with_comments(store, prefix).map(|(obj, _)| obj)
}

/// Stands in for another program that edits the file while verso is between
/// reading and replacing it, or changes the document once a share URL is
/// looked up.
#[cfg(test)]
pub(crate) mod outside_edit {
    use super::Store;
    use std::cell::RefCell;

    type Edit = Box<dyn FnMut(&Store)>;

    thread_local! {
        static EDIT: RefCell<Option<Edit>> = const { RefCell::new(None) };
    }

    /// Clears the edit when dropped.
    #[must_use]
    pub(crate) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            EDIT.with(|e| e.borrow_mut().take());
        }
    }

    /// Run `edit` before every working copy replacement on this thread, and after
    /// every [`super::open_shared`].
    pub(crate) fn before_each_write(edit: impl FnMut(&Store) + 'static) -> Guard {
        EDIT.with(|e| *e.borrow_mut() = Some(Box::new(edit)));
        Guard
    }

    /// Write `text` to the file before the next replacement on this thread.
    pub(crate) fn before_next_write(text: &str) -> Guard {
        let mut text = Some(text.to_string());
        before_each_write(move |store| {
            if let Some(text) = text.take() {
                std::fs::write(store.working_copy_path(), text).unwrap();
            }
        })
    }

    pub(crate) fn run(store: &Store) {
        EDIT.with(|e| {
            if let Some(edit) = e.borrow_mut().as_mut() {
                edit(store);
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use verso_core::store::{AuthorConfig, Config};

    const AGENT: Agent = Agent(None);

    /// A document `doc.md` with `text` committed. Its author is in its config,
    /// so the tests don't depend on the environment.
    pub(crate) fn doc(text: &str) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(dir.path(), "doc").unwrap();
        let author = AuthorConfig {
            name: "Ann".to_string(),
            email: "ann@example.com".to_string(),
        };
        let config = Config {
            author: Some(author),
            ..store.read_config().unwrap()
        };
        store.write_config(&config).unwrap();

        let content_hash = canon::content_hash("");
        let contributor = "verso-merge".to_string();
        let rev = Revision {
            rev_id: Revision::compute_id(&[], &contributor, None, &content_hash, &[]),
            parents: vec![],
            contributor,
            message: None,
            content_hash: content_hash.clone(),
            assets: vec![],
            created_at: now_iso8601(),
            session: None,
        };
        store.store_object(&content_hash, b"").unwrap();
        store.store_revision(&rev).unwrap();
        store.write_head(&rev.rev_id).unwrap();
        commit_text(&store, text);
        (dir, store)
    }

    fn commit_text(store: &Store, text: &str) -> Outcome<Commit> {
        fs::write(store.working_copy_path(), text).unwrap();
        commit(store, None, AGENT).unwrap()
    }

    fn comment(store: &Store, new: NewComment) -> OpResult<CommentInfo> {
        add_comment(store, new, AGENT)
    }

    #[test]
    fn placeholders_cant_be_saved_as_an_author() {
        assert!(check_author_to_save("Name", "email").is_err());
        assert!(check_author_to_save("Name", "a@localhost").is_ok());
    }

    #[test]
    fn the_set_author_command_allows_leading_dashes() {
        assert_eq!(
            set_author_command(Path::new("-a.md"), "-x", "x@example.com"),
            "verso config ./-a.md set author -- '-x <x@example.com>'"
        );
    }

    #[test]
    fn list_annotations_groups_threads() {
        let (_dir, store) = doc("One\n");
        let add = |id: &str, status: &str, at: u32, root: Option<&str>| {
            let record = json!({
                "id": id, "type": "comment", "status": status, "contributor": "c", "body": id,
                "thread_id": root.unwrap_or(id), "parent_comment_id": root,
                "created_at": format!("2026-01-01T00:00:0{at}.000Z"),
            });
            store.append_comment(&record.to_string()).unwrap();
        };
        // Stored before the thread's first comment and out of order, as after a merge.
        add("late", "active", 3, Some("open"));
        add("b", "active", 2, Some("open"));
        add("a", "active", 2, Some("open"));
        add("gone", "deleted", 2, Some("open"));
        add("open", "active", 1, None);
        add("done", "resolved", 1, None);
        add("after", "active", 2, Some("done"));
        add("lost", "active", 2, Some("missing"));

        let ids = |all| -> Vec<(String, Vec<String>)> {
            let threads = list_annotations(&store, all).unwrap().value.threads;
            let ids = |t: Thread| (t.comment.id, t.replies.into_iter().map(|r| r.id).collect());
            threads.into_iter().map(ids).collect()
        };
        let thread = |id: &str, replies: &[&str]| {
            let replies = replies.iter().map(|r| r.to_string()).collect();
            (id.to_string(), replies)
        };
        assert_eq!(
            ids(false),
            [thread("open", &["a", "b", "late"]), thread("lost", &[])]
        );
        assert_eq!(
            ids(true),
            [
                thread("open", &["a", "b", "gone", "late"]),
                thread("done", &["after"]),
                thread("lost", &[]),
            ]
        );
        assert_eq!(review_status(&store).unwrap().value.open_threads, 2);

        // `status` and `list_comments` go by thread too.
        let status = status(&store).unwrap().value;
        assert_eq!((status.open_threads, status.resolved_threads), (2, 1));
        let listed = |all| -> Vec<String> {
            let comments = list_comments(&store, all).unwrap().value;
            comments.into_iter().map(|c| c.id).collect()
        };
        assert_eq!(listed(false), ["late", "b", "a", "open", "lost"]);
        assert_eq!(listed(true).len(), 8);
    }

    /// Records from before `type` and `thread_id`, and from other programs.
    #[test]
    fn list_annotations_reads_old_records() {
        let (_dir, store) = doc("One\n");
        let add = |record: serde_json::Value| store.append_comment(&record.to_string()).unwrap();
        let old = |id: &str, status: &str, parent: Option<&str>, at: &str| {
            json!({
                "id": id, "status": status, "contributor": "c", "body": id,
                "parent_comment_id": parent, "created_at": at,
            })
        };
        let at = "2026-01-01T00:00:00Z";
        add(old("aa-done", "resolved", None, at));
        add(old("bb-reply", "active", Some("aa-done"), at));
        add(old("cc-reply", "active", Some("bb-reply"), at));
        // As `comment add --reply-to` once made for a reply without a `thread_id`.
        let mut inherited = old("dd-reply", "active", Some("cc-reply"), at);
        inherited["thread_id"] = json!("cc-reply");
        add(inherited);
        // Replies to each other, in no thread.
        add(old("ee-loop", "active", Some("ff-loop"), at));
        add(old("ff-loop", "deleted", Some("ee-loop"), at));

        let new = NewComment {
            body: "new",
            reply_to: Some("dd"),
            ..Default::default()
        };
        let new = comment(&store, new).unwrap().value;
        assert_eq!(new.thread_id.as_deref(), Some("aa-done"));

        let open = list_annotations(&store, false).unwrap().value.threads;
        let open: Vec<&str> = open.iter().map(|t| t.comment.id.as_str()).collect();
        assert_eq!(open, ["ee-loop"]);
        assert_eq!(review_status(&store).unwrap().value.open_threads, 1);
        let all = list_annotations(&store, true).unwrap().value.threads;
        assert_eq!(all[0].comment.id, "aa-done");
        assert_eq!(all[0].replies.len(), 4);
    }

    #[test]
    fn list_comments_leaves_out_a_resolved_one_without_an_id() {
        let (_dir, store) = doc("One\n");
        for status in ["active", "resolved"] {
            let record = json!({ "type": "comment", "status": status, "body": status });
            store.append_comment(&record.to_string()).unwrap();
        }
        let listed = list_comments(&store, false).unwrap().value;
        let bodies: Vec<&str> = listed.iter().map(|c| c.body.as_str()).collect();
        assert_eq!(bodies, ["active"]);
    }

    #[test]
    fn a_reply_without_an_id_is_in_its_thread() {
        let (_dir, store) = doc("One\n");
        let add = |record: serde_json::Value| store.append_comment(&record.to_string()).unwrap();
        add(json!({ "id": "done", "status": "resolved", "body": "done" }));
        add(json!({ "status": "active", "body": "by parent", "parent_comment_id": "done" }));
        add(json!({
            "status": "active", "body": "by thread", "parent_comment_id": "missing",
            "thread_id": "done",
        }));

        let status = status(&store).unwrap().value;
        assert_eq!((status.open_threads, status.resolved_threads), (0, 1));
        assert_eq!(review_status(&store).unwrap().value.open_threads, 0);
        assert!(list_comments(&store, false).unwrap().value.is_empty());
        assert_eq!(list_comments(&store, true).unwrap().value.len(), 3);
        let threads = |all| list_annotations(&store, all).unwrap().value.threads;
        assert!(threads(false).is_empty());
        assert_eq!(threads(true).len(), 1);
        assert_eq!(threads(true)[0].replies.len(), 2);
    }

    /// Takes minutes if each reply's chain is followed separately.
    #[test]
    fn thread_roots_follows_long_chains_of_old_replies() {
        let count = 50_000;
        let mut records: Vec<serde_json::Value> = (0..count)
            .map(|i: usize| {
                let parent = i.checked_sub(1).map(|parent| parent.to_string());
                json!({ "id": i.to_string(), "parent_comment_id": parent })
            })
            .collect();
        assert_eq!(thread_roots(&records), vec![Some(0); count]);
        records.reverse();
        assert_eq!(thread_roots(&records), vec![Some(count - 1); count]);
        // Without its first comment, and then in a circle.
        let first = records.pop().unwrap();
        assert_eq!(thread_roots(&records), vec![None; count - 1]);
        records.push(first);
        records[count - 1]["parent_comment_id"] = json!((count - 1).to_string());
        assert_eq!(thread_roots(&records), vec![None; count]);
    }

    #[test]
    fn an_untyped_comment_can_be_resolved() {
        let (_dir, store) = doc("One\n");
        let made = comment(&store, on_line(1)).unwrap().value;
        let mut record = store.read_comments().unwrap().remove(0);
        record.as_object_mut().unwrap().remove("type");
        store.append_comment(&record.to_string()).unwrap();
        assert_eq!(review_status(&store).unwrap().value.open_threads, 1);
        assert_eq!(list_comments(&store, false).unwrap().value.len(), 1);
        resolve_comment(&store, &made.id, AGENT).unwrap();
        assert_eq!(review_status(&store).unwrap().value.open_threads, 0);
    }

    #[test]
    fn replies_are_in_order_of_time() {
        let (_dir, store) = doc("One\n");
        let add = |id: &str, parent: Option<&str>, at: &str| {
            let record = json!({
                "id": id, "type": "comment", "status": "active", "contributor": "c",
                "body": id, "thread_id": "root", "parent_comment_id": parent, "created_at": at,
            });
            store.append_comment(&record.to_string()).unwrap();
        };
        add("root", None, "2026-01-01T00:00:00Z");
        add("d", Some("root"), "2026-01-01T00:00:01.500Z");
        // The same time, written in three ways.
        add("c", Some("root"), "2026-01-01T00:00:01.000Z");
        add("b", Some("root"), "2026-01-01T00:00:01Z");
        add("a", Some("root"), "2026-01-01T02:00:01+02:00");
        let threads = list_annotations(&store, false).unwrap().value.threads;
        let ids: Vec<&str> = threads[0].replies.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c", "d"]);
    }

    #[test]
    fn comment_bodies_are_normalized() {
        let (_dir, store) = doc("One\n");
        let new = NewComment {
            body: "cafe\u{301}",
            timestamp: Some("2026-01-01T00:00:00Z"),
            ..Default::default()
        };
        let made = comment(&store, new).unwrap().value;
        assert_eq!(made.body, "caf\u{e9}");
        let at = "2026-01-01T00:00:00.000Z";
        let id = objects::compute_comment_id(&made.contributor, at, "caf\u{e9}", None, None);
        assert_eq!(made.id, id);
    }

    #[test]
    fn annotations_have_a_location_at_head() {
        // `é` is one character but two bytes.
        let (_dir, store) = doc("Café é\n\nSame\n\n- [ ] Same\n\n---\n\nLast one\n");
        let on = |target| {
            let new = NewComment {
                body: "Hm",
                target: Some(target),
                ..Default::default()
            };
            comment(&store, new).unwrap().value.id
        };
        let quote = |text: &str, occurrence| AnchorTarget::Quote {
            text: text.to_string(),
            occurrence,
        };
        let second = on(quote("Same", Some(2)));
        let first = on(quote("Same", Some(1)));
        // From the list marker on, so it starts before the block's text.
        let item = on(AnchorTarget::Line(5));
        let rule = on(AnchorTarget::Line(7));
        let last = on(quote("one", None));
        let suggested = suggest(&store, &quote("é é", None), "x").unwrap().value.id;

        let tokens: Vec<String> = read(&store, &ReadOptions::default())
            .unwrap()
            .value
            .blocks
            .into_iter()
            .map(|block| block.token)
            .collect();
        let found = list_annotations(&store, false).unwrap().value;
        assert_eq!(Some(&found.head), store.read_head().unwrap().as_ref());
        let at = |id: &String| {
            let Location { token, line } = found.locations[id].clone();
            (token, line)
        };
        assert_eq!(at(&suggested), (Some(tokens[0].clone()), 1));
        assert_eq!(at(&first), (Some(tokens[1].clone()), 3));
        assert_eq!(at(&second), (Some(tokens[2].clone()), 5));
        assert_eq!(at(&item), (Some(tokens[2].clone()), 5));
        assert_eq!(at(&rule), (None, 7));
        assert_eq!(at(&last), (Some(tokens[3].clone()), 9));

        // Stale, with the offsets that it had in a text that wasn't committed.
        let mut record = store.read_comments().unwrap();
        record.retain(|obj| obj["id"] == second.as_str());
        record[0]["anchor_state"] = json!("stale");
        store.append_comment(&record[0].to_string()).unwrap();
        let found = list_annotations(&store, false).unwrap().value;
        assert!(!found.locations.contains_key(&second));
        assert!(found.locations.contains_key(&first));

        // Moved by a commit, and gone by it.
        commit_text(&store, "New\n\nCafé é\n\nLast one\n");
        let found = list_annotations(&store, false).unwrap().value;
        assert_eq!(found.locations[&last].line, 5);
        assert!(!found.locations.contains_key(&rule));
    }

    fn on_line(line: usize) -> NewComment<'static> {
        NewComment {
            body: "Hm",
            target: Some(AnchorTarget::Line(line)),
            ..Default::default()
        }
    }

    fn quoting(text: &str) -> NewComment<'static> {
        NewComment {
            target: Some(AnchorTarget::Quote {
                text: text.to_string(),
                occurrence: None,
            }),
            ..on_line(1)
        }
    }

    #[track_caller]
    fn assert_fails<T: fmt::Debug>(result: OpResult<T>, kind: ErrorKind) -> String {
        let error = result.unwrap_err();
        assert_eq!(error.kind, kind, "{:#}", error.cause);
        format!("{:#}", error.cause)
    }

    /// It is kept, and the revision has the text that was asked for.
    #[test]
    fn a_file_written_while_its_document_is_created_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("new.md");
        let by = By {
            author: Some("Bot <bot@example.com>"),
            ..By::default()
        };
        let _guard = outside_edit::before_next_write("theirs\n");
        let new = new_document(&file, Some("ours"), by).unwrap().value;
        assert!(new.changed_meanwhile);
        assert_eq!(fs::read_to_string(&file).unwrap(), "theirs\n");
        let store = open(&file).unwrap();
        let rev = store.read_revision(&new.rev_id).unwrap();
        assert_eq!(store.read_object(&rev.content_hash).unwrap(), b"ours\n");
    }

    /// Not even if it is the same text, which it may have been told to write too.
    #[test]
    fn a_file_written_just_before_the_store_is_locked_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("new.md");
        let by = By {
            author: Some("Bot <bot@example.com>"),
            ..By::default()
        };
        crate::cli::tests::write_before_new_locks("same\n");
        let error = new_document(&file, Some("same\n"), by).unwrap_err();
        assert_eq!(error.kind, ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&file).unwrap(), "same\n");
        assert!(!dir.path().join(".verso.new").exists());
    }

    std::thread_local! {
        /// A directory that another program makes just before a new document's is.
        static MAKE_BEFORE_NEW_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn before_new_dir(dir: &Path) {
        if MAKE_BEFORE_NEW_DIR.with_borrow(|made| made.as_deref() == Some(dir)) {
            fs::create_dir(dir).unwrap();
        }
    }

    /// Only the directories that it made itself are removed.
    #[test]
    fn a_failed_creation_keeps_directories_of_others() {
        let dir = tempfile::tempdir().unwrap();
        // Fails once the directories are there.
        let by = By {
            author: Some("malformed"),
            ..By::default()
        };
        let archive = dir.path().join("archive");
        fs::create_dir(&archive).unwrap();
        let file = dir.path().join("scratch/../archive/memo.md");
        new_document(&file, Some("Hi"), by).unwrap_err();
        assert!(!dir.path().join("scratch").exists());
        assert_eq!(fs::read_dir(&archive).unwrap().count(), 0);

        MAKE_BEFORE_NEW_DIR.set(Some(dir.path().join("a/theirs")));
        let file = dir.path().join("a/theirs/ours/memo.md");
        new_document(&file, Some("Hi"), by).unwrap_err();
        MAKE_BEFORE_NEW_DIR.set(None);
        let theirs = dir.path().join("a/theirs");
        assert_eq!(fs::read_dir(&theirs).unwrap().count(), 0);
    }

    /// Without `text`, that is adopted, but still not deleted if a later step fails.
    #[cfg(unix)]
    #[test]
    fn a_failed_creation_keeps_text_it_adopted_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("new.md");
        let by = By {
            author: Some("Bot <bot@example.com>"),
            ..By::default()
        };
        crate::cli::tests::write_before_new_locks("theirs\n");
        let _guard = outside_edit::before_each_write(|store| {
            let head = store.verso_dir().join("HEAD");
            fs::remove_file(&head).unwrap();
            fs::create_dir_all(head.join("x")).unwrap();
        });
        new_document(&file, None, by).unwrap_err();
        assert_eq!(fs::read_to_string(&file).unwrap(), "theirs\n");
        assert!(!dir.path().join(".verso.new").exists());
    }

    /// Rolling back doesn't delete what another program wrote.
    #[cfg(unix)]
    #[test]
    fn a_failed_creation_keeps_a_file_written_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        // Also the same text as is to be written.
        for theirs in [Some("theirs\n"), Some("ours\n"), None] {
            let file = dir.path().join("sub/new.md");
            let by = By {
                author: Some("Bot <bot@example.com>"),
                ..By::default()
            };
            // HEAD can't be written over a directory.
            let _guard = outside_edit::before_each_write(move |store| {
                let head = store.verso_dir().join("HEAD");
                fs::remove_file(&head).unwrap();
                fs::create_dir_all(head.join("x")).unwrap();
                if let Some(theirs) = theirs {
                    fs::write(store.working_copy_path(), theirs).unwrap();
                }
            });
            new_document(&file, Some("ours"), by).unwrap_err();
            assert!(!dir.path().join("sub/.verso.new").exists());
            if let Some(theirs) = theirs {
                assert_eq!(fs::read_to_string(&file).unwrap(), theirs);
                fs::remove_dir_all(dir.path().join("sub")).unwrap();
            } else {
                assert!(!dir.path().join("sub").exists());
            }
        }
    }

    #[test]
    fn a_file_without_a_store_is_not_a_document() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["doc.md", "doc.txt"] {
            let error = open(&dir.path().join(name)).unwrap_err();
            assert_eq!(error.kind, ErrorKind::NotADocument);
        }
        let (dir, _) = doc("one\n");
        open(&dir.path().join("doc.md")).unwrap();
    }

    #[test]
    fn anchoring_needs_a_clean_working_copy() {
        let (_dir, store) = doc("one\n");
        fs::write(store.working_copy_path(), "two\n").unwrap();
        assert_fails(comment(&store, on_line(1)), ErrorKind::DirtyWorkingCopy);
        assert_fails(comment(&store, quoting("one")), ErrorKind::DirtyWorkingCopy);
        // A comment on the whole document has no anchor.
        let new = NewComment {
            target: None,
            ..on_line(1)
        };
        assert_eq!(comment(&store, new).unwrap().value.anchor_state, None);
    }

    const LONG: &str = "---\nt: x\n---\n\n# Title\n\n[a]: b\n\n- One\n  - [x] two\n\n```sh\n\nrun one\n```\n\n***\n\n| a |\n|---|\n| One |\n| b |\n\n[c]: d\n";

    fn read_with(store: &Store, options: ReadOptions) -> Document {
        read(store, &options).unwrap().value
    }

    fn texts(document: &Document) -> Vec<&str> {
        document.blocks.iter().map(|b| b.text.as_str()).collect()
    }

    #[test]
    fn reading_everything_gives_the_document() {
        for text in [LONG, "***\n", "\n", "one\n"] {
            let (_dir, store) = doc(text);
            let document = read_with(&store, ReadOptions::default());
            assert_eq!(document.working_copy, text);
            assert_eq!(document.to_markdown(false), text);

            let anchored = document.to_markdown(true);
            let mut tokens = document.blocks.iter().map(|b| format!("[{}]\n", b.token));
            let without_tokens: String = anchored
                .split_inclusive('\n')
                .filter(|line| {
                    let is_token = tokens.clone().next().as_deref() == Some(*line);
                    if is_token {
                        tokens.next();
                    }
                    !is_token
                })
                .collect();
            assert_eq!(without_tokens, text);
            assert_eq!(tokens.next(), None);
        }
    }

    #[test]
    fn reading_reports_uncommitted_changes_and_reads_them() {
        let (_dir, store) = doc("one\n");
        let clean = read(&store, &ReadOptions::default()).unwrap();
        assert!(!clean.value.modified);
        assert_eq!(clean.notices, []);

        // Not a change, as committing it would do nothing.
        fs::write(store.working_copy_path(), "\u{feff}one \r\n").unwrap();
        let formatted = read(&store, &ReadOptions::default()).unwrap();
        assert!(!formatted.value.modified);
        assert_eq!(formatted.value.working_copy, "\u{feff}one \r\n");
        assert_eq!(formatted.value.blocks[0].token, clean.value.blocks[0].token);

        fs::write(store.working_copy_path(), "two\n").unwrap();
        let edited = read(&store, &ReadOptions::default()).unwrap();
        assert!(edited.value.modified);
        assert_eq!(edited.value.head, clean.value.head);
        assert_eq!(texts(&edited.value), ["two"]);
        assert_eq!(edited.notices[0].kind, NoticeKind::Uncommitted);
    }

    #[test]
    fn read_options_combine() {
        let (_dir, store) = doc(LONG);
        let all = read_with(&store, ReadOptions::default());
        assert_eq!((all.total_blocks, all.matching_blocks), (8, 8));

        let one = ReadOptions {
            grep: Some("ONE"),
            ..Default::default()
        };
        let found = read_with(&store, one.clone());
        assert_eq!(texts(&found), ["One", "run one", "| One |"]);
        assert_eq!((found.total_blocks, found.matching_blocks), (8, 3));

        let options = ReadOptions {
            offset: 1,
            limit: Some(1),
            max_block_chars: Some(4),
            ..one
        };
        let part = read_with(&store, options);
        assert_eq!((part.total_blocks, part.matching_blocks), (8, 3));
        let [block] = &part.blocks[..] else { panic!() };
        assert_eq!((block.text.as_str(), block.cut), ("run ", true));
        assert_eq!(block.index, 4);
        assert_eq!((block.start_line, block.end_line), (14, 14));
        // The token is still for the whole block.
        assert_eq!(block.token, all.blocks[4].token);
        let resolved = blocks::resolve(LONG, &block.token).unwrap();
        assert_eq!(resolved.text(LONG), "run one");
        assert_eq!(
            part.to_markdown(true),
            format!(
                "[{}]\n```sh\n\nrun … [3 more characters]\n```\n",
                block.token
            )
        );

        let past_the_end = ReadOptions {
            offset: 100,
            ..Default::default()
        };
        let none = read_with(&store, past_the_end);
        assert_eq!((none.total_blocks, none.blocks.len()), (8, 0));
        assert_eq!(none.to_markdown(true), "");
    }

    #[test]
    fn markdown_of_some_blocks_shows_where_others_were_left_out() {
        let (_dir, store) = doc(LONG);
        let markdown = |options| read_with(&store, options).to_markdown(false);
        let middle = ReadOptions {
            offset: 1,
            limit: Some(2),
            ..Default::default()
        };
        assert_eq!(markdown(middle), "# Title\n\n[a]: b\n\n- One\n");
        let grep = |text| ReadOptions {
            grep: Some(text),
            ..Default::default()
        };
        assert_eq!(
            markdown(grep("o")),
            "- One\n  - [x] two\n\n```sh\n\nrun one\n```\n\n| One |\n"
        );
        // Text that isn't in a block isn't found, or shown.
        assert_eq!(markdown(grep("t: x")), "---\nt: x\n---\n");
        assert_eq!(markdown(grep("| b |")), "| b |\n");
        assert_eq!(markdown(grep("[a]")), "");
        let (_dir, store) = doc("***\n");
        assert_eq!(read_with(&store, grep("*")).to_markdown(false), "");
    }

    #[test]
    fn searching_ignores_case_whitespace_and_unicode_form() {
        let (_dir, store) = doc("CAFÉ 😀\n\nΟΔΟΣΑ\n\nStraße\n\nlast\n  year\n\n\u{390}\n");
        for (needle, found) in [
            ("cafe\u{301} 😀", "CAFÉ 😀"),
            ("οδος", "ΟΔΟΣΑ"),
            ("STRASSE", "Straße"),
            // These fold to different sequences, equal once normalized.
            ("\u{3aa}\u{301}", "\u{390}"),
            ("last year", "last\n  year"),
            ("T\nY", "last\n  year"),
        ] {
            let options = ReadOptions {
                grep: Some(needle),
                ..Default::default()
            };
            assert_eq!(texts(&read_with(&store, options)), [found]);
        }
        let cut = ReadOptions {
            max_block_chars: Some(5),
            ..Default::default()
        };
        let document = read_with(&store, cut);
        assert_eq!(
            texts(&document),
            ["CAFÉ ", "ΟΔΟΣΑ", "Straß", "last\n", "\u{390}"]
        );
        let cuts: Vec<bool> = document.blocks.iter().map(|b| b.cut).collect();
        assert_eq!(cuts, [true, false, true, true, false]);
    }

    #[test]
    fn unknown_ids_and_text_do_not_match() {
        let (_dir, store) = doc("one\n");
        let unknown = "0123456789abcdef";
        let no_match = ErrorKind::NoMatch;
        assert_fails(resolve_comment(&store, unknown, AGENT), no_match);
        assert_fails(apply_suggestion(&store, unknown, false, AGENT), no_match);
        assert_fails(reject_suggestion(&store, unknown, None, AGENT), no_match);
        assert_fails(comment(&store, quoting("three")), no_match);
        let reply = NewComment {
            target: None,
            reply_to: Some(unknown),
            ..on_line(1)
        };
        assert_fails(comment(&store, reply), no_match);

        // The text is in HEAD but no longer in the working copy.
        let id = create_suggestion(&store, &AnchorTarget::Line(1), "ONE", None, AGENT)
            .unwrap()
            .value
            .id;
        fs::write(store.working_copy_path(), "two\n").unwrap();
        assert_fails(apply_suggestion(&store, &id, false, AGENT), no_match);
    }

    #[test]
    fn repeated_text_and_short_ids_are_ambiguous() {
        let (_dir, store) = doc("one\n\none\n");
        let ambiguous = ErrorKind::Ambiguous;
        assert_fails(comment(&store, quoting("one")), ambiguous);
        let id = create_suggestion(&store, &AnchorTarget::Line(1), "ONE", None, AGENT)
            .unwrap()
            .value
            .id;
        // The anchor's position is of no use once the text has changed.
        fs::write(store.working_copy_path(), "one\n\none\n\ntwo\n").unwrap();
        assert_fails(apply_suggestion(&store, &id, false, AGENT), ambiguous);
        fs::write(store.working_copy_path(), "one\n\none\n").unwrap();

        comment(&store, on_line(1)).unwrap();
        comment(&store, on_line(3)).unwrap();
        // The empty prefix matches every comment.
        assert_fails(resolve_comment(&store, "", AGENT), ambiguous);

        for n in ["1", "2"] {
            let mut other = store.read_comments().unwrap().remove(0);
            other["id"] = json!(format!("aaaaaaaa{n}"));
            store.append_comment(&other.to_string()).unwrap();
        }
        let prefix = "aaaaaaaa";
        assert_fails(apply_suggestion(&store, prefix, false, AGENT), ambiguous);
        assert_fails(reject_suggestion(&store, prefix, None, AGENT), ambiguous);
    }

    #[test]
    fn closed_comments_and_decided_suggestions_stay_so() {
        let (_dir, store) = doc("one\n\ntwo\n");
        let id = comment(&store, on_line(1)).unwrap().value.id;
        resolve_comment(&store, &id, AGENT).unwrap();
        assert_fails(resolve_comment(&store, &id, AGENT), ErrorKind::NotActive);

        let id = create_suggestion(&store, &AnchorTarget::Line(1), "ONE", None, AGENT)
            .unwrap()
            .value
            .id;
        let rejected = reject_suggestion(&store, &id, Some(" no "), AGENT).unwrap();
        assert_eq!(rejected.value.status, "rejected");
        assert_eq!(rejected.value.rejection_reason.as_deref(), Some("no"));
        assert!(rejected.value.rejected_by.is_some());
        let not_pending = ErrorKind::NotPending;
        // Not by its author either: only `verso serve` lets them undo the rejection.
        assert_fails(apply_suggestion(&store, &id, false, AGENT), not_pending);
        assert_fails(apply_suggestion(&store, &id, true, AGENT), not_pending);
        assert_fails(accept_suggestion(&store, &id, None, AGENT), not_pending);
        assert_fails(reject_suggestion(&store, &id, None, AGENT), not_pending);
        assert_eq!(store.read_working_copy().unwrap(), "one\n\ntwo\n");
    }

    #[test]
    fn suggestions_with_detached_anchors_are_not_applied() {
        let text = "The quick brown fox jumps over the lazy dog.";
        let (_dir, store) = doc(&format!("{text}\n\nzzz\n"));
        let id = create_suggestion(&store, &AnchorTarget::Line(1), "New.", None, AGENT)
            .unwrap()
            .value
            .id;
        let state = || list_suggestions(&store, false).unwrap().value[0].anchor_state;
        assert_eq!(state(), Some(AnchorState::Attached));

        let edited = text.replace("lazy", "crazy");
        let outcome = commit_text(&store, &format!("{edited}\n\nzzz\n"));
        assert_eq!(outcome.notices[0].kind, NoticeKind::Anchor);
        assert_eq!(state(), Some(AnchorState::Stale));
        let stale = ErrorKind::StaleAnchor;
        assert_fails(apply_suggestion(&store, &id, false, AGENT), stale);

        commit_text(&store, "zzz\n");
        assert_eq!(state(), Some(AnchorState::Orphaned));
        let orphaned = ErrorKind::OrphanedAnchor;
        assert_fails(apply_suggestion(&store, &id, false, AGENT), orphaned);
    }

    /// Committing text that only contains the anchored text, or has it elsewhere.
    #[test]
    fn a_suggestion_is_not_applied_to_text_that_only_looks_the_same() {
        for (text, exact, new, edited) in [
            ("Cost: $10\n", "10", "20", "Cost: $100\n"),
            ("Fox\n", "Fox", "Dog", "The Foxes ran.\n"),
            (
                "Total: 10 units.\n\nCost: 20 dollars.\n",
                "20",
                "25",
                "Total: 20 units.\n\nCost: 30 dollars.\n",
            ),
        ] {
            let (_dir, store) = doc(text);
            let id = create_suggestion(&store, &quote(exact, None), new, None, AGENT)
                .unwrap()
                .value
                .id;
            // It stays stale after a commit that changes something else.
            for now in [edited.to_string(), format!("{edited}\nMore.\n")] {
                commit_text(&store, &now);
                let listed = list_suggestions(&store, false).unwrap().value;
                assert_eq!(listed[0].anchor_state, Some(AnchorState::Stale));
                let result = apply_suggestion(&store, &id, false, AGENT);
                assert_fails(result, ErrorKind::StaleAnchor);
                assert_eq!(store.read_working_copy().unwrap(), now);
            }
        }
    }

    fn quote(text: &str, occurrence: Option<usize>) -> AnchorTarget {
        let text = text.to_string();
        AnchorTarget::Quote { text, occurrence }
    }

    /// The target of the `n`th block (0-based) of the working copy.
    fn token(store: &Store, n: usize) -> AnchorTarget {
        let blocks = read_with(store, ReadOptions::default()).blocks;
        AnchorTarget::Token(blocks[n].token.clone())
    }

    fn suggest(store: &Store, target: &AnchorTarget, text: &str) -> OpResult<SuggestionInfo> {
        create_suggestion(store, target, text, None, AGENT)
    }

    /// `result` failed, having written nothing. Returns the message and the
    /// lines and texts of the candidates.
    #[track_caller]
    fn assert_no_target<T: fmt::Debug>(
        store: &Store,
        result: OpResult<T>,
        kind: ErrorKind,
    ) -> (String, Vec<(usize, String)>) {
        let error = result.unwrap_err();
        assert_eq!(error.kind, kind, "{:#}", error.cause);
        assert_eq!(
            store.read_comments().unwrap(),
            Vec::<serde_json::Value>::new()
        );
        let blocks = read_with(store, ReadOptions::default()).blocks;
        for candidate in &error.candidates {
            let block = blocks
                .iter()
                .find(|b| Some(&b.token) == candidate.token.as_ref());
            if let Some(block) = block {
                assert!((block.start_line..=block.end_line).contains(&candidate.line));
            }
        }
        let places = error.candidates.into_iter().map(|c| (c.line, c.text));
        (format!("{:#}", error.cause), places.collect())
    }

    fn edits(json: serde_json::Value) -> Vec<BatchEdit> {
        serde_json::from_value(json).unwrap()
    }

    fn apply(store: &Store, json: serde_json::Value) -> OpResult<AppliedEdits> {
        apply_edits(store, &edits(json), ApplyOptions::default(), AGENT)
    }

    /// The file, `HEAD` and `comments.jsonl`.
    fn state(store: &Store) -> (String, Option<String>, Vec<serde_json::Value>) {
        (
            store.read_working_copy().unwrap(),
            store.read_head().unwrap(),
            store.read_comments().unwrap(),
        )
    }

    /// The text after applying the batch to `text`, and each edit's lines.
    #[track_caller]
    fn applied(text: &str, json: serde_json::Value) -> (String, Vec<(usize, usize)>) {
        let (_dir, store) = doc(text);
        let before = store.read_head().unwrap().unwrap();
        let result = apply(&store, json).unwrap().value;
        assert!(result.committed);
        let head = store.read_head().unwrap().unwrap();
        assert_eq!(result.rev_id, head);
        assert_eq!(store.read_revision(&head).unwrap().parents, [before]);
        let text = store.read_working_copy().unwrap();
        assert_eq!(text, head_text(&store).unwrap());
        let lines = result.edits.iter().map(|e| (e.start_line, e.end_line));
        (text, lines.collect())
    }

    #[test]
    fn a_batch_is_one_revision_and_reanchors() {
        let (_dir, store) = doc("# T\n\nold one\n\ntwo\n\nthree\n");
        comment(&store, quoting("two")).unwrap();
        let AnchorTarget::Token(three) = token(&store, 3) else {
            unreachable!()
        };
        let before = store.read_head().unwrap().unwrap();
        let batch = edits(json!([
            { "anchor": three, "replacement": "3" },
            { "exact": "old one", "replacement": "a new\r\none" },
        ]));
        let options = ApplyOptions {
            expected_head: None,
            base: Some(&before[..8]),
            message: Some("Edit"),
            dry_run: false,
        };
        let result = apply_edits(&store, &batch, options, AGENT).unwrap().value;
        let rev = store.read_revision(&result.rev_id).unwrap();
        assert_eq!(rev.parents, [before]);
        assert_eq!(rev.message.as_deref(), Some("Edit"));
        let (text, head, comments) = state(&store);
        assert_eq!(text, "# T\n\na new\none\n\ntwo\n\n3\n");
        assert_eq!(head.as_ref(), Some(&result.rev_id));
        assert_eq!(comments[0]["anchor"]["rev"], json!(result.rev_id));
        assert_eq!(comments[0]["anchor"]["start"], 16);
        let lines = |start_line, end_line| EditedLines {
            start_line,
            end_line,
        };
        assert_eq!(result.edits, [lines(8, 8), lines(3, 4)]);
    }

    #[test]
    fn one_bad_edit_of_six_changes_nothing() {
        let (_dir, store) = doc("a\n\nb\n\nc\n\nd\n\nsome longer text\n\nsame same\n");
        comment(&store, quoting("b")).unwrap();
        let before = state(&store);
        let log = || fs::read(store.verso_dir().join("comments.jsonl")).unwrap();
        let log_before = log();
        let mut batch = json!([
            { "exact": "a", "occurrence": 1, "replacement": "1" },
            { "exact": "b", "replacement": "2" },
            { "exact": "c", "replacement": "3" },
            { "exact": "some longer test", "replacement": "4" },
            { "exact": "d", "replacement": "5" },
            { "exact": "longer", "replacement": "6" },
        ]);
        let error = apply(&store, batch.clone()).unwrap_err();
        assert_eq!(error.kind, ErrorKind::EditsFailed);
        assert_eq!(error.failed_edits.len(), 1);
        let failed = &error.failed_edits[0];
        assert_eq!((failed.index, failed.kind), (3, ErrorKind::NoMatch));
        assert_eq!(failed.candidates[0].text, "some longer text");
        let message = format!("{:#}", error.cause);
        assert!(
            message.starts_with(
                "1 of 6 edits can't be applied, so nothing was changed:\n  edits[3]: "
            ) && message.contains("line 9: some longer text"),
            "{message}"
        );
        assert_eq!(state(&store), before);
        assert_eq!(log(), log_before);

        batch[3]["exact"] = json!("some");
        apply(&store, batch).unwrap();
    }

    #[test]
    fn every_failed_edit_is_listed() {
        let (_dir, store) = doc("one two three\n\nsame same\n");
        let before = state(&store);
        let batch = json!([
            { "exact": "one two", "replacement": "x" },
            { "exact": "same", "replacement": "x" },
            { "exact": "two three", "replacement": "" },
            { "exact": "same", "occurrence": 3, "replacement": "x" },
            { "replacement": "x" },
            { "anchor": "00000000", "exact": "one", "replacement": "x" },
            { "anchor": "00000000", "occurrence": 1, "replacement": "x" },
            { "anchor": "00000000", "replacement": "x" },
            { "exact": "", "replacement": "x" },
            { "exact": "same", "occurrence": 2, "replacement": "x" },
        ]);
        let error = apply(&store, batch).unwrap_err();
        let kinds: Vec<_> = error
            .failed_edits
            .iter()
            .map(|e| (e.index, e.kind))
            .collect();
        use ErrorKind::*;
        let expected = [
            (0, Overlap),
            (1, Ambiguous),
            (2, Overlap),
            (3, InvalidInput),
            (4, InvalidInput),
            (5, InvalidInput),
            (6, InvalidInput),
            (7, NoMatch),
            (8, InvalidInput),
        ];
        assert_eq!(kinds, expected);
        let message = |i: usize| error.failed_edits[i].message.as_str();
        assert_eq!(message(0), "overlaps edits[2]");
        assert_eq!(message(2), "overlaps edits[0]");
        assert!(message(1).contains("pass `occurrence` N"), "{}", message(1));
        assert!(message(3).starts_with("`occurrence` 3 is out of range"));
        assert_eq!(error.failed_edits[1].candidates.len(), 2);
        assert_eq!(state(&store), before);

        let many = vec![json!({ "exact": "one", "replacement": "x" }); MAX_EDITS + 1];
        assert_fails(apply(&store, json!(many)), InvalidInput);
    }

    #[test]
    fn the_closest_blocks_are_only_looked_for_while_there_are_steps_left() {
        let search = Search {
            steps: Cell::new(250),
            ..Search::new("some text\n")
        };
        let mut found = Vec::new();
        for _ in 0..3 {
            found.push(closest_blocks(&search, "same").len());
        }
        // Each takes 240 steps, and one that was started is finished.
        assert_eq!(found, [1, 1, 0]);
    }

    #[test]
    fn adjacent_edits_and_deletions() {
        let edit =
            |exact: &str, replacement: &str| json!({ "exact": exact, "replacement": replacement });
        let list = "- a\n- b\n- c\n";
        let cases = [
            (
                "ab cd\n",
                json!([edit("b", "2"), edit("a", "1")]),
                "12 cd\n",
                vec![(1, 1), (1, 1)],
            ),
            // An emptied line goes, next to other edits too.
            (
                list,
                json!([edit("- b", ""), edit("- c", "- C")]),
                "- a\n- C\n",
                vec![(2, 2), (2, 2)],
            ),
            (
                list,
                json!([edit("- b", ""), edit("- c", "")]),
                "- a\n",
                vec![(1, 1), (1, 1)],
            ),
            // Also if it takes several deletions.
            (
                "a\nb c d\ne\n",
                json!([edit("d", ""), edit("b", ""), edit("c", "")]),
                "a\ne\n",
                vec![(2, 2); 3],
            ),
            // Something else is left on the line.
            (
                "a\nb c d\ne\n",
                json!([edit("d", "D"), edit("b", ""), edit("c", "")]),
                "a\n D\ne\n",
                vec![(2, 2); 3],
            ),
            (
                "a\nb  \nc\n",
                json!([edit("b", ""), edit("  \nc", "x")]),
                "a\nx\n",
                vec![(2, 2); 2],
            ),
            // Not a line break of two spaces, but one that was there stays.
            (
                "a b c\nd\n",
                json!([edit("b", ""), edit("c", "")]),
                "a\nd\n",
                vec![(1, 1); 2],
            ),
            (
                "a b  \nd\n",
                json!([edit(" b", "")]),
                "a  \nd\n",
                vec![(1, 1)],
            ),
            (
                "ab  c\nd\n",
                json!([edit("b", ""), edit("c", "")]),
                "a\nd\n",
                vec![(1, 1); 2],
            ),
            // Other whitespace between deletions goes too.
            (
                "a\nX\u{a0}Y\nb\n",
                json!([edit("X", ""), edit("Y", "")]),
                "a\nb\n",
                vec![(2, 2); 2],
            ),
            // A CR and the LF after it are one line break.
            (
                "one\nnext\n",
                json!([edit("one", "two\r")]),
                "two\nnext\n",
                vec![(1, 1)],
            ),
            // Blank lines at the end of a replacement that are removed.
            (
                "Xy\n",
                json!([edit("X", "A\n\n\n\n")]),
                "A\n\n\ny\n",
                vec![(1, 3)],
            ),
            (
                "a\n\nX\n",
                json!([edit("X", "A\nB\n\n\n\n\n")]),
                "a\n\nA\nB\n",
                vec![(3, 4)],
            ),
            // Canonicalization removes blank lines before the last edit.
            (
                "a\n\nb\n\né\n",
                json!([edit("b", "\n\n\n\nB\nB"), edit("é", "e\u{301}")]),
                "a\n\n\nB\nB\n\né\n",
                vec![(3, 5), (7, 7)],
            ),
        ];
        for (text, batch, expected, lines) in cases {
            assert_eq!(applied(text, batch), (expected.to_string(), lines));
        }
    }

    #[test]
    fn deletions_next_to_each_other_do_not_leave_an_indent() {
        for (before, after) in [("", " F\n"), ("- ", "-  F\n"), ("x ", "x  F\n")] {
            let batch = ["a", "b", "c", "d", "e"].map(|w| json!({ "exact": w, "replacement": "" }));
            let (text, _) = applied(&format!("{before}a b c d e F\n"), json!(batch));
            assert_eq!(text, after);
        }
    }

    #[test]
    fn deleting_a_block_keeps_its_marker() {
        let (_dir, store) = doc("- a\n- b\n");
        let AnchorTarget::Token(b) = token(&store, 1) else {
            unreachable!()
        };
        apply(&store, json!([{ "anchor": b, "replacement": "" }])).unwrap();
        assert_eq!(state(&store).0, "- a\n-\n");
    }

    #[test]
    fn a_full_batch_reanchors_a_suggestion() {
        let words: Vec<String> = (0..MAX_EDITS).map(|i| format!("w{i:03}")).collect();
        let (_dir, store) = doc(&format!("{}\n\nlast\n", words.join("\n\n")));
        suggest(&store, &quote("last", None), "end").unwrap();
        let batch = words
            .iter()
            .map(|word| json!({ "exact": word, "replacement": "longer" }));
        let rev = apply(&store, batch.collect()).unwrap().value.rev_id;
        let suggestion = &state(&store).2[0];
        assert_eq!(suggestion["anchor"]["rev"], json!(rev));
        assert_eq!(suggestion["status"], "pending");
        let id = suggestion["id"].as_str().unwrap();
        apply_suggestion(&store, id, true, AGENT).unwrap();
        assert!(state(&store).0.ends_with("longer\n\nend\n"));
    }

    #[cfg(unix)]
    #[test]
    fn a_batch_that_cannot_be_committed_is_taken_back() {
        use std::os::unix::fs::PermissionsExt as _;
        // Whether another program changes the file before it is put back.
        for meddle in [false, true] {
            let (_dir, store) = doc("one\n");
            let before = state(&store);
            let set_mode = |store: &Store, mode| {
                fs::set_permissions(store.verso_dir(), fs::Permissions::from_mode(mode)).unwrap();
            };
            let mut writes = 0;
            let edit = outside_edit::before_each_write(move |store| {
                writes += 1;
                // From when the file is written, HEAD can't be.
                set_mode(store, 0o500);
                if writes == 2 && meddle {
                    fs::write(store.working_copy_path(), "1\n\nmine\n").unwrap();
                }
            });
            let result = apply(&store, json!([{ "exact": "one", "replacement": "1" }]));
            set_mode(&store, 0o700);
            drop(edit);
            let message = format!("{:#}", result.unwrap_err().cause);
            assert_eq!(
                message.contains("may still be in the file"),
                meddle,
                "{message}"
            );
            let after = state(&store);
            assert_eq!((after.1, after.2), (before.1, before.2));
            assert_eq!(after.0, if meddle { "1\n\nmine\n" } else { "one\n" });
        }
    }

    /// The type, old and new state, and text of each.
    fn changes(changes: &[AnchorChange]) -> Vec<(&str, AnchorState, AnchorState, &str)> {
        changes
            .iter()
            .map(|c| {
                (
                    c.obj_type.as_str(),
                    c.old_state,
                    c.new_state,
                    c.exact.as_str(),
                )
            })
            .collect()
    }

    /// The `anchor_changes` of a batch, which must be the same in a dry run.
    #[track_caller]
    fn changes_of(store: &Store, json: serde_json::Value) -> Vec<AnchorChange> {
        let options = ApplyOptions {
            dry_run: true,
            ..Default::default()
        };
        let before = state(store);
        let dry = apply_edits(store, &edits(json.clone()), options, AGENT).unwrap();
        assert_eq!(state(store), before);
        let real = apply(store, json).unwrap();
        assert_eq!(dry.value.anchor_changes, real.value.anchor_changes);
        let count = |notices: &[Notice]| {
            let kinds = notices.iter().map(|n| n.kind);
            kinds.filter(|kind| *kind == NoticeKind::Anchor).count()
        };
        assert_eq!(count(&dry.notices), count(&real.notices));
        assert_eq!(
            count(&real.notices) == 0,
            real.value.anchor_changes.is_empty()
        );
        real.value.anchor_changes
    }

    #[test]
    fn edits_list_what_they_make_stale_or_orphaned() {
        use AnchorState::{Attached, Orphaned, Stale};
        const FOX: &str = "The quick brown fox jumps over the lazy dog.";
        let (_dir, store) = doc(&format!("{FOX}\n\nWe launch in May.\n\nLast one.\n"));
        let on_fox = comment(&store, quoting(FOX)).unwrap().value.id;
        comment(&store, quoting("in May")).unwrap();
        create_suggestion(&store, &quote("May", None), "June", None, AGENT).unwrap();

        // Attached still, though it moves.
        let moved = json!([{ "exact": "Last one.", "replacement": "The last." },
            { "exact": "We launch", "replacement": "They will launch" }]);
        assert_eq!(changes_of(&store, moved), []);
        // An edit that changes nothing.
        let same = json!([{ "exact": "in May", "replacement": "in May" }]);
        assert_eq!(changes_of(&store, same), []);

        let stale = changes_of(
            &store,
            json!([{ "exact": "lazy", "replacement": "sleepy" }]),
        );
        assert_eq!(changes(&stale), [("comment", Attached, Stale, FOX)]);
        assert_eq!(stale[0].id, on_fox);

        // What was stale already isn't listed again.
        let rewritten = json!([
            { "exact": "They will launch in May.", "replacement": "The release date is not set." },
        ]);
        let orphaned = changes_of(&store, rewritten);
        assert_eq!(
            changes(&orphaned),
            [
                ("comment", Attached, Orphaned, "in May"),
                ("suggestion", Attached, Orphaned, "May"),
            ]
        );

        // Nor what was orphaned, but a stale one that is orphaned now is.
        let removed = json!([
            { "exact": FOX.replace("lazy", "sleepy"), "replacement": "" },
            { "exact": "The release date is not set.", "replacement": "Not yet." },
        ]);
        let removed = changes_of(&store, removed);
        assert_eq!(changes(&removed), [("comment", Stale, Orphaned, FOX)]);
    }

    #[test]
    fn the_commit_warning_names_the_first_few() {
        let (_dir, store) = doc("a1 b2 c3 d4 e5 f6 g7\n\nzzz\n");
        let on = ["a1", "b2", "c3", "d4", "e5", "f6", "g7"];
        let ids = on.map(|exact| comment(&store, quoting(exact)).unwrap().value.id);
        let outcome = commit_text(&store, "zzz\n");
        assert_eq!(outcome.value.anchor_changes.len(), 7);
        let [notice] = outcome.notices.as_slice() else {
            panic!("{:?}", outcome.notices);
        };
        let lines: Vec<&str> = notice.message.lines().collect();
        assert!(lines[0].starts_with("7 anchor(s) are ORPHANED"));
        assert_eq!(lines.len(), 7);
        for change in &outcome.value.anchor_changes[..5] {
            assert!(ids.contains(&change.id));
            let line = format!("  comment {} on \"{}\"", change.id, change.exact);
            assert!(lines.contains(&line.as_str()), "{line}");
        }
        assert_eq!(lines[6], "  and 2 more");
    }

    /// With and without a commit. Neither the suggestion itself, nor one that it
    /// rules out, nor what an earlier uncommitted edit does.
    #[test]
    fn applying_a_suggestion_lists_what_it_orphans() {
        use AnchorState::{Attached, Orphaned};
        for and_commit in [true, false] {
            let (_dir, store) = doc("We launch in May.\n\nzzz\n\nqqq 123\n");
            comment(&store, quoting("in May")).unwrap();
            comment(&store, quoting("qqq 123")).unwrap();
            let suggest = |exact: &str, new: &str| {
                let made = create_suggestion(&store, &quote(exact, None), new, None, AGENT);
                made.unwrap().value.id
            };
            let id = suggest("We launch in May.", "The release date is not set.");
            let ruled_out = suggest("launch in May", "start");
            if !and_commit {
                fs::write(store.working_copy_path(), "We launch in May.\n\nzzz\n").unwrap();
            }
            let applied = apply_suggestion(&store, &id, and_commit, AGENT).unwrap();
            assert_eq!(applied.value.not_applicable, [ruled_out]);
            let listed = changes(&applied.value.anchor_changes);
            assert_eq!(listed, [("comment", Attached, Orphaned, "in May")]);
            let warnings = applied.notices.iter();
            let warnings: Vec<_> = warnings.filter(|n| n.kind == NoticeKind::Anchor).collect();
            assert_eq!(warnings.len(), 1);
            let text = &warnings[0].message;
            assert_eq!(text.contains("once this is committed"), !and_commit);
        }
    }

    /// Leaving out the anchors that an edit can't affect gives the same as looking for
    /// all of them.
    #[test]
    fn a_forecast_is_the_same_as_reanchoring_everything() {
        for text in [
            "Intro é\n- B\n- next one\n\nWe läunch in May 10.\n\n\
             > Quoted text\n\n| a | b |\n|---|---|\n| c | d |\n\nWe läunch in May 10.\n",
            "Intro\n\n1. B\n2. next\n10) last one\n\nText 1. B\n",
            "Intro\n- [x] B\n- [ ] next\n\n[^a b]: Note\n[c]: d\n",
            "same x\n\nsame x\n\nsame x\n\nother\n",
            "Intro\n\n    first\n    second\nB\n\nC\n\nx B y\n",
        ] {
            forecast_all(text);
            forecast_pairs(text, 500);
        }
    }

    /// Where the words and what is between them begin in `text`, and comments all over it.
    fn comments_all_over(text: &str) -> (Vec<usize>, Vec<serde_json::Value>) {
        let chars: Vec<char> = text.chars().collect();
        let is_word = |i: usize| chars.get(i).is_some_and(|c| c.is_alphanumeric());
        let bounds: Vec<usize> = (0..=chars.len())
            .filter(|&i| i == 0 || is_word(i) != is_word(i - 1))
            .collect();
        let mut comments = Vec::new();
        for (n, &start) in bounds.iter().enumerate() {
            for &end in bounds[n + 1..].iter().take(4) {
                comments.push(json!({
                    "id": format!("{start}-{end}"), "type": "comment", "status": "active",
                    "anchor": build_anchor(text, "r1", start, end),
                }));
            }
        }
        (bounds, comments)
    }

    /// Compare the two after pairs of edits, the first of them not committed either.
    #[track_caller]
    fn forecast_pairs(text: &str, pairs: usize) {
        let (_, comments) = comments_all_over(text);
        // Always the same numbers.
        let mut seed = 1u64;
        let mut below = |n: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        let mut edit = |text: &str| {
            let chars: Vec<char> = text.chars().collect();
            let start = below(chars.len() + 1);
            let end = (start + below(6)).min(chars.len());
            let new = ["", "", "x", "\n", "\n\n", " ", "B", "Other words"][below(8)];
            let (before, after) = (&chars[..start], &chars[end..]);
            let edited: String = before
                .iter()
                .copied()
                .chain(new.chars())
                .chain(after.iter().copied())
                .collect();
            canon::canonicalize(&edited)
        };
        for _ in 0..pairs {
            let before = edit(text);
            let edited = edit(&before);
            let texts = [text, &before, &edited];
            let expected = forecast_anchor_changes(&comments, texts, usize::MAX);
            let changes = forecast_anchor_changes(&comments, texts, 0);
            assert_eq!(changes, expected, "{texts:?}");
        }
    }

    /// Compare the two for each small edit of `text`.
    #[track_caller]
    fn forecast_all(text: &str) {
        let chars: Vec<char> = text.chars().collect();
        let (bounds, comments) = comments_all_over(text);
        let mut found = 0;
        for (n, &start) in bounds.iter().enumerate() {
            for &end in bounds[n..].iter().take(3) {
                for new in ["", "x", "\n\n", "Other words"] {
                    let edit: String = chars[..start].iter().collect();
                    let edit = edit + new + &chars[end..].iter().collect::<String>();
                    let edited = canon::canonicalize(&edit);
                    let expected =
                        reanchored(comments.clone(), &edited, UNCOMMITTED, &mut Vec::new()).1;
                    let changes = forecast_anchor_changes(&comments, [text, text, &edited], 0);
                    assert_eq!(changes, expected, "{edited:?}");
                    found += changes.len();
                }
            }
        }
        assert!(found > 0);
    }

    /// With an earlier edit that isn't committed: its changes don't count, but matter.
    #[test]
    fn a_forecast_is_about_the_last_edit() {
        use AnchorState::{Attached, Orphaned, Stale};
        let forecast = |exact: &str, texts: [&str; 3]| {
            let start = texts[0].find(exact).unwrap();
            let anchor = build_anchor(texts[0], "r1", start, start + exact.len());
            let comment = json!({
                "id": "c", "type": "comment", "status": "active", "anchor": anchor,
            });
            let changes = forecast_anchor_changes(std::slice::from_ref(&comment), texts, 0);
            assert_eq!(changes, uncommitted_anchor_changes(&[comment], texts));
            let states = changes.first().map(|c| (c.old_state, c.new_state));
            states
        };
        const FOX: &str = "The quick brown fox jumps over the lazy dog.";
        let sleepy = FOX.replace("lazy", "sleepy");
        assert_eq!(
            forecast(FOX, [FOX, &sleepy, "None."]),
            Some((Stale, Orphaned))
        );
        assert_eq!(forecast(FOX, [FOX, "None.", "Nothing."]), None);
        // Each edit takes away one edge of the block, in either order.
        for (item, next) in [
            ("- ", "- "),
            ("1. ", "2. "),
            ("1) ", "2) "),
            ("- [x] ", "- "),
            ("[^a b]: ", "- "),
        ] {
            let committed = format!("Intro\n\n{item}B\n{next}next\n");
            let last = "Intro B\nnext\n";
            for before in [
                format!("Intro B\n{next}next\n"),
                format!("Intro\n\n{item}B\nnext\n"),
            ] {
                let texts = [&*committed, &*before, last];
                assert_eq!(forecast("B", texts), Some((Attached, Stale)), "{texts:?}");
            }
        }
        let text = "Intro.\n\nB\n\nTail.\n";
        let texts = [text, text, "aaaaaaaaBa\n\nB\n\nTail.\n"];
        assert_eq!(forecast("B", texts), Some((Attached, Stale)));
        // Lines further above say whether an indented line is code.
        let texts = [
            "Intro\n\n    first\n    second\nB\n\nC\n",
            "Intro\n\n    first\n    second\nB\nC\n",
            "Intro\n    first\n    second\nB\nC\n",
        ];
        assert_eq!(forecast("B", texts), Some((Attached, Stale)));
        // The same words are now where the last ones were.
        let committed = "same x\n\nsame x\n\nsame x\n\nother\n";
        let edited = "same Other wordssame x\n\nsame x\n\nother\n";
        let mut comment = json!({ "id": "c", "type": "comment", "status": "active" });
        comment["anchor"] = json!(build_anchor(committed, "r1", 16, 22));
        let changes = forecast_anchor_changes(&[comment], [committed, committed, edited], 0);
        assert_eq!(
            super::tests::changes(&changes),
            [("comment", Attached, Stale, "same x")]
        );
    }

    #[test]
    fn a_warning_shows_no_control_characters() {
        let change = AnchorChange {
            id: "a\u{1b}b".to_string(),
            obj_type: "comment".to_string(),
            old_state: AnchorState::Attached,
            new_state: AnchorState::Stale,
            exact: "x\u{1b}[31m\n\u{202e}y".to_string(),
        };
        let notices = anchor_notices(&[change], ChangeTime::Now);
        let (_, named) = notices[0].message.split_once('\n').unwrap();
        assert!(!named.contains(crate::terminal::is_control), "{named:?}");
    }

    #[test]
    fn a_dry_run_shows_what_the_real_run_commits() {
        let (_dir, store) = doc("a\n\nb\n\nc\n");
        comment(&store, quoting("b")).unwrap();
        let before = state(&store);
        let old = head_text(&store).unwrap();
        let batch = edits(json!([
            { "exact": "b", "replacement": "" },
            { "exact": "c", "replacement": "C  \n\n\n\n\nd\t" },
        ]));
        let options = ApplyOptions {
            dry_run: true,
            ..Default::default()
        };
        let dry = apply_edits(&store, &batch, options, AGENT).unwrap().value;
        assert!(!dry.committed);
        let bad_agent = Agent(Some(OsStr::new("a\nb")));
        let refused = apply_edits(&store, &batch, options, bad_agent);
        assert_fails(refused, ErrorKind::InvalidInput);
        assert_eq!(Some(&dry.rev_id), before.1.as_ref());
        assert_eq!(state(&store), before);

        let real = apply_edits(&store, &batch, ApplyOptions::default(), AGENT);
        let real = real.unwrap().value;
        assert_eq!((real.diff, &real.edits), (None, &dry.edits));
        let label = format!("revision/{}", &dry.rev_id[..12]);
        let diff = unified_diff(&old, &head_text(&store).unwrap(), &label, "edited");
        assert!(diff.contains("-b\n"));
        assert_eq!(dry.diff, Some(diff));
    }

    #[test]
    fn a_batch_is_refused_if_the_document_is_not_as_expected() {
        let (_dir, store) = doc("one\n");
        let old = store.read_head().unwrap().unwrap();
        commit_text(&store, "one\n\ntwo\n");
        let batch = || json!([{ "exact": "one", "replacement": "1" }]);

        // HEAD moved.
        let unknown = "0".repeat(64);
        let before = state(&store);
        let with_base = |base| {
            let options = ApplyOptions {
                base: Some(base),
                ..Default::default()
            };
            apply_edits(&store, &edits(batch()), options, AGENT)
        };
        assert_fails(with_base(&old), ErrorKind::HeadMoved);
        assert_fails(with_base(&unknown), ErrorKind::InvalidInput);
        assert_fails(with_base("abc"), ErrorKind::InvalidInput);
        assert_eq!(state(&store), before);

        // The file changes while it is written.
        let edit = outside_edit::before_next_write("one\n\nmine\n");
        let message = assert_fails(apply(&store, batch()), ErrorKind::WorkingCopyChanged);
        assert!(!message.contains("may still be in the file"), "{message}");
        drop(edit);
        let mine = ("one\n\nmine\n".to_string(), before.1, before.2);
        assert_eq!(state(&store), mine);

        // And now has uncommitted changes.
        assert_fails(apply(&store, batch()), ErrorKind::DirtyWorkingCopy);
        assert_eq!(state(&store), mine);

        // Differences that a commit would ignore are none.
        fs::write(store.working_copy_path(), "one\r\n\r\ntwo").unwrap();
        apply(&store, batch()).unwrap();
        assert_eq!(state(&store).0, "1\n\ntwo\n");
    }

    #[test]
    fn a_refused_batch_stores_no_revision() {
        let (_dir, store) = doc("one\n");
        let stored = || {
            fs::read_dir(store.verso_dir().join("objects"))
                .unwrap()
                .count()
        };
        let before = stored();
        let batch = || json!([{ "exact": "one", "replacement": "1" }]);
        let edit = outside_edit::before_next_write("mine\n");
        assert_fails(apply(&store, batch()), ErrorKind::WorkingCopyChanged);
        drop(edit);
        assert_eq!(stored(), before);
    }

    #[test]
    fn a_batch_is_refused_if_the_comments_cannot_be_read() {
        let (_dir, store) = doc("one\n");
        fs::write(store.verso_dir().join("comments.jsonl"), "{\n").unwrap();
        let head = store.read_head().unwrap();
        let batch = json!([{ "exact": "one", "replacement": "1" }]);
        let message = assert_fails(apply(&store, batch), ErrorKind::Other);
        assert!(message.contains("comments.jsonl"), "{message}");
        assert_eq!(store.read_working_copy().unwrap(), "one\n");
        assert_eq!(store.read_head().unwrap(), head);
    }

    /// `HEAD` can move after the caller looked at it, before the lock is taken.
    #[test]
    fn a_commit_is_refused_if_head_is_not_the_expected_one() {
        let (_dir, store) = doc("one\n");
        let old = store.read_head().unwrap().unwrap();
        commit_text(&store, "one\n\ntwo\n");
        let target = AnchorTarget::Line(1);
        let made = create_suggestion(&store, &target, "ONE", None, AGENT).unwrap();
        let id = made.value.id;
        let head = store.read_head().unwrap().unwrap();
        let before = state(&store);

        let edit = |expected| {
            let options = ApplyOptions {
                // Doesn't stand in for the expected one.
                base: Some(&head),
                expected_head: Some(expected),
                ..Default::default()
            };
            let batch = edits(json!([{ "exact": "two", "replacement": "2" }]));
            apply_edits(&store, &batch, options, AGENT)
        };
        assert_fails(edit(&old), ErrorKind::HeadMoved);
        let refused = accept_suggestion(&store, &id, Some(&old), AGENT);
        assert_fails(refused, ErrorKind::HeadMoved);
        assert_eq!(state(&store), before);

        accept_suggestion(&store, &id, Some(&head), AGENT).unwrap();
    }

    #[test]
    fn a_reply_does_not_resolve_its_thread() {
        let (_dir, store) = doc("one\n");
        let root = comment(&store, on_line(1)).unwrap().value.id;
        let reply_to = |id: &str| {
            let new = NewComment {
                body: "reply",
                reply_to: Some(id),
                ..Default::default()
            };
            add_comment(&store, new, AGENT).unwrap().value.id
        };
        let reply = reply_to(&root);
        let nested = reply_to(&reply);
        for id in [&reply, &nested] {
            let refused = resolve_thread(&store, id, AGENT);
            let message = assert_fails(refused, ErrorKind::InvalidInput);
            assert!(message.contains(&root), "{message}");
        }
        assert_eq!(list_comments(&store, false).unwrap().value.len(), 3);
        resolve_thread(&store, &root, AGENT).unwrap();
        assert!(list_comments(&store, false).unwrap().value.is_empty());

        // Without its thread, it is listed as one.
        let path = store.verso_dir().join("comments.jsonl");
        let records = fs::read_to_string(&path).unwrap();
        let only: String = records
            .lines()
            .filter(|line| line.contains(&format!("\"id\":\"{reply}\"")))
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(&path, only).unwrap();
        resolve_thread(&store, &reply, AGENT).unwrap();
    }

    /// As when saving the new anchors failed after a commit.
    #[test]
    fn the_next_commit_reanchors_what_an_earlier_one_did_not() {
        let (_dir, store) = doc("one\n\ntwo\n\nthree\n");
        comment(&store, quoting("two")).unwrap();
        comment(&store, quoting("three")).unwrap();
        let path = store.verso_dir().join("comments.jsonl");
        let before = fs::read_to_string(&path).unwrap();
        let start = |text: &str| {
            let comments = store.read_comments().unwrap();
            let anchor = |c: &serde_json::Value| c["anchor"].clone();
            let found = comments.iter().map(anchor).find(|a| a["exact"] == text);
            let anchor = found.unwrap();
            (anchor["start"].clone(), anchor["rev"].clone())
        };

        let batch = json!([{ "exact": "one", "replacement": "longer" }]);
        apply(&store, batch).unwrap();
        // Only the first of the two new records was saved.
        let after = fs::read_to_string(&path).unwrap();
        let saved = after.strip_prefix(&before).unwrap();
        assert_eq!(saved.lines().count(), 2);
        let first = saved.lines().next().unwrap();
        fs::write(&path, format!("{before}{first}\n")).unwrap();
        assert_eq!((start("two").0, start("three").0), (json!(8), json!(10)));

        let batch = json!([{ "exact": "longer", "replacement": "longest" }]);
        let rev = apply(&store, batch).unwrap().value.rev_id;
        assert_eq!(start("two"), (json!(9), json!(rev)));
        assert_eq!(start("three"), (json!(14), json!(rev)));
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_batch_takes_back_only_what_it_wrote() {
        use std::os::unix::fs::PermissionsExt as _;
        let batch = || edits(json!([{ "exact": "one", "replacement": "1" }]));
        let options = ApplyOptions::default();
        let set_mode = |store: &Store, mode| {
            fs::set_permissions(store.verso_dir(), fs::Permissions::from_mode(mode)).unwrap();
        };

        // Another program writes the same text first, and HEAD can't be written.
        let (_dir, store) = doc("one\n");
        let edit = outside_edit::before_each_write(move |store| {
            fs::write(store.working_copy_path(), "1\n").unwrap();
            set_mode(store, 0o500);
        });
        let result = apply_edits(&store, &batch(), options, AGENT);
        drop(edit);
        set_mode(&store, 0o700);
        result.unwrap_err();
        assert_eq!(store.read_working_copy().unwrap(), "1\n");

        // It fails before it writes, so it doesn't touch the file at all.
        let (_dir, store) = doc("one\n");
        let _edit = outside_edit::before_each_write(|_| panic!("wrote the file"));
        let bad_agent = Agent(Some(OsStr::new("a\nb")));
        let refused = apply_edits(&store, &batch(), options, bad_agent);
        assert_fails(refused, ErrorKind::InvalidInput);
    }

    /// They can change after `edit` and `accept` found them unchanged.
    #[test]
    fn the_assets_committed_are_the_ones_checked() {
        let (dir, store) = doc("a\n");
        let write = |name: &str, data: &str| {
            fs::create_dir_all(dir.path().join("assets")).unwrap();
            fs::write(dir.path().join("assets").join(name), data).unwrap();
        };
        write("x.png", "1");
        write("new.png", "1");
        let working = "a\n\n![](assets/x.png)\n\n![](assets/later.png)\n";
        commit_text(&store, working);
        let before = state(&store);
        let commit = |text: &str| {
            let by = AGENT.into();
            commit_edited(&store, working, text, None, by, &mut Vec::new(), &mut false)
        };
        let refused = |text: &str| {
            let e = commit(text).unwrap_err();
            let failure = e.downcast_ref::<Failure>().unwrap();
            assert_eq!(failure.kind, ErrorKind::DirtyWorkingCopy);
            assert_eq!(state(&store), before);
        };
        let edited = working.replace("a\n\n", "b\n\n![](assets/new.png)\n\n");

        write("x.png", "2");
        refused(&edited);
        // Also if the text stays the same.
        refused(working);
        write("x.png", "1");
        // It was missing when the text was committed.
        write("later.png", "1");
        refused(&edited);
        fs::remove_file(dir.path().join("assets/later.png")).unwrap();

        // The edit itself adds this one.
        let rev = commit(&edited).unwrap().rev_id;
        let assets = store.read_revision(&rev).unwrap().assets;
        let paths: Vec<_> = assets.iter().map(|a| a.path.as_str()).collect();
        assert_eq!(paths, ["assets/new.png", "assets/x.png"]);
    }

    #[test]
    fn a_malformed_anchor_is_a_notice() {
        let (_dir, store) = doc("one\n\ntwo\n");
        let made = comment(&store, on_line(3)).unwrap().value;
        let mut bad = store.read_comments().unwrap().remove(0);
        bad["id"] = json!("5a5a5a5a5a5a5a5a");
        bad["anchor"] = json!({ "rev": 1 });
        store.append_comment(&bad.to_string()).unwrap();
        bad["id"] = json!("6b6b6b6b6b6b6b6b");
        bad["status"] = json!("resolved");
        store.append_comment(&bad.to_string()).unwrap();

        let outcome = commit_text(&store, "1\n\ntwo\n");
        assert_eq!(outcome.notices.len(), 1, "{:?}", outcome.notices);
        let notice = &outcome.notices[0];
        assert_eq!(notice.kind, NoticeKind::MalformedAnchor);
        assert!(notice.message.contains("comment (5a5a5a5a5a5a5a5a)"));
        let comments = store.read_comments().unwrap();
        let moved = comments.iter().find(|c| c["id"] == json!(made.id)).unwrap();
        assert_eq!(moved["anchor"]["rev"], json!(outcome.value.rev_id));
    }

    #[test]
    fn a_batch_does_not_commit_changed_assets() {
        let (dir, store) = doc("a\n");
        let asset = dir.path().join("assets/x.png");
        fs::create_dir(dir.path().join("assets")).unwrap();
        fs::write(&asset, "1").unwrap();
        commit_text(&store, "a\n\n![](assets/x.png)\n");
        let batch = || json!([{ "exact": "a", "occurrence": 1, "replacement": "b" }]);

        fs::write(&asset, "2").unwrap();
        let before = state(&store);
        assert_fails(apply(&store, batch()), ErrorKind::DirtyWorkingCopy);
        assert_eq!(state(&store), before);

        // One that is missing stays recorded, as in a commit.
        fs::remove_file(&asset).unwrap();
        let rev = apply(&store, batch()).unwrap().value.rev_id;
        assert_eq!(store.read_revision(&rev).unwrap().assets.len(), 1);
    }

    #[test]
    fn a_batch_that_changes_nothing_makes_no_revision() {
        let (_dir, store) = doc("one\n");
        let before = state(&store);
        for batch in [
            json!([]),
            json!([{ "exact": "one", "replacement": "one  \t" }]),
        ] {
            assert!(!apply(&store, batch).unwrap().value.committed);
            assert_eq!(state(&store), before);
        }
    }

    #[test]
    fn suggestions_by_token_or_quote_apply_where_they_were_made() {
        const TEXT: &str = "# T\n\nSame.\n\n- é one\n  two\n\nSame.\n\n```\na\n\nb\n```\n\nSame.\n";
        let (_dir, scratch) = doc(TEXT);
        let cases = [
            // Identical blocks, which have no context to tell them apart.
            (token(&scratch, 1), "Same.\n\n- é", "X\n\n- é"),
            (token(&scratch, 3), "two\n\nSame.", "two\n\nX"),
            (token(&scratch, 5), "```\n\nSame.", "```\n\nX"),
            (quote("Same.", Some(2)), "two\n\nSame.", "two\n\nX"),
            // Several lines: a list item, a code block, and two paragraphs.
            (token(&scratch, 2), "é one\n  two", "X"),
            (token(&scratch, 4), "a\n\nb", "X"),
            (quote("two\n\nSame", None), "two\n\nSame", "X"),
            // Wrapped differently.
            (quote("one two", None), "one\n  two", "X"),
            (quote(" one\ntwo Same. ", None), " one\n  two\n\nSame.", "X"),
            (AnchorTarget::Line(8), "two\n\nSame.", "two\n\nX"),
        ];
        for (target, from, to) in cases {
            let (_dir, store) = doc(TEXT);
            let made = suggest(&store, &target, "X").unwrap().value;
            let anchor: Anchor = serde_json::from_value(made.anchor.clone().unwrap()).unwrap();
            assert!(reanchor::anchor_holds_exact(TEXT, &anchor), "{target:?}");
            assert!(from.contains(&anchor.exact), "{target:?}: {anchor:?}");
            apply_suggestion(&store, &made.id, true, AGENT).unwrap();
            let expected = TEXT.replacen(from, to, 1);
            assert_eq!(store.read_working_copy().unwrap(), expected, "{target:?}");
        }
    }

    fn store_text(store: &Store) -> String {
        store.read_working_copy().unwrap()
    }

    #[test]
    fn spaces_at_the_ends_of_a_quote_are_kept() {
        let (_dir, store) = doc("one\ntwo three.\n");
        for (text, exact) in [
            ("one two ", "one\ntwo "),
            ("one two  three", "one\ntwo three"),
            // The line break isn't, on either side.
            (" two\nthree", "two three"),
            ("one ", "one"),
        ] {
            let made = suggest(&store, &quote(text, None), "new ").unwrap().value;
            assert_eq!(made.original(), exact, "{text:?}");
        }
        let id = list_suggestions(&store, false).unwrap().value[0].id.clone();
        apply_suggestion(&store, &id, false, AGENT).unwrap();
        assert_eq!(store_text(&store), "new three.\n");
    }

    #[test]
    fn context_stays_within_the_block() {
        let text = "# Title\n- first\n- second one\n- third\n";
        for (target, prefix, suffix) in [
            (quote("second", None), "", " one"),
            (quote("one", None), "second ", ""),
            (AnchorTarget::Line(3), "", ""),
        ] {
            let anchor = resolve_target("r", text, &target).unwrap();
            let context = (&*anchor.prefix, &*anchor.suffix);
            assert_eq!(context, (prefix, suffix), "{target:?}");
        }
    }

    #[test]
    fn a_comment_that_fails_registers_nobody() {
        let (_dir, store) = doc("One.\n");
        let files = || {
            let read = |name| fs::read(store.verso_dir().join(name)).ok();
            (read("contributors.jsonl"), read("config.toml"))
        };
        let before = files();
        let target = |target| NewComment {
            target: Some(target),
            author: Some("Bob <bob@example.com>"),
            ..on_line(1)
        };
        assert_fails(
            comment(&store, target(quote("Two", None))),
            ErrorKind::NoMatch,
        );
        let unknown = AnchorTarget::Token("deadbeef".into());
        assert_fails(comment(&store, target(unknown)), ErrorKind::NoMatch);
        let reply = NewComment {
            target: None,
            reply_to: Some("0123456789abcdef"),
            ..target(quote("One", None))
        };
        comment(&store, reply).unwrap_err();
        assert_eq!(files(), before);
        comment(&store, target(quote("One", None))).unwrap();
        assert_ne!(files(), before);
    }

    #[test]
    fn applying_never_picks_another_copy() {
        // Matches can overlap.
        let (_dir, store) = doc("a a a\n");
        let made = suggest(&store, &quote("a a", Some(2)), "X").unwrap().value;
        apply_suggestion(&store, &made.id, false, AGENT).unwrap();
        assert_eq!(store.read_working_copy().unwrap(), "a X\n");

        let (_dir, store) = doc("Same.\n\nMid.\n\nSame.\n");
        let made = suggest(&store, &quote("Same.", Some(2)), "X")
            .unwrap()
            .value;
        // The one it is for may be gone, or have moved.
        for text in ["Same.\n\nMid.\n", "New.\n\nSame.\n\nMid.\n\nSame.\n"] {
            fs::write(store.working_copy_path(), text).unwrap();
            let result = apply_suggestion(&store, &made.id, false, AGENT);
            let message = assert_fails(result, ErrorKind::Ambiguous);
            assert!(message.contains("commit first"), "{message}");
            assert_eq!(store.read_working_copy().unwrap(), text);
        }
        // What is left may only differ in whitespace.
        let (_dir, wrapped) = doc("one two\n\nMid.\n\none\ntwo\n");
        let first = suggest(&wrapped, &quote("one two", None), "X").unwrap();
        fs::write(wrapped.working_copy_path(), "Mid.\n\none\ntwo\n").unwrap();
        let result = apply_suggestion(&wrapped, &first.value.id, false, AGENT);
        assert_fails(result, ErrorKind::Ambiguous);
        // Not even if it looks just the same now.
        fs::write(wrapped.working_copy_path(), "Mid.\n\none two\n").unwrap();
        let result = apply_suggestion(&wrapped, &first.value.id, false, AGENT);
        assert_fails(result, ErrorKind::Ambiguous);

        // Other line endings aren't an edit, also for text on several lines.
        let (_dir, lines) = doc("One\ntwo.\n\nOne two.\n");
        let first = suggest(&lines, &token(&lines, 0), "X").unwrap().value;
        fs::write(lines.working_copy_path(), "One\r\ntwo.\r\n\r\nOne two.\r\n").unwrap();
        apply_suggestion(&lines, &first.id, false, AGENT).unwrap();
        let after = store_text(&lines);
        assert_eq!(after, "X\r\n\r\nOne two.\r\n");

        // The same text, though not the same bytes.
        fs::write(store.working_copy_path(), "Same.\r\n\r\nMid.\r\n\r\nSame.").unwrap();
        apply_suggestion(&store, &made.id, false, AGENT).unwrap();
        assert_eq!(
            store.read_working_copy().unwrap(),
            "Same.\r\n\r\nMid.\r\n\r\nX"
        );
    }

    #[test]
    fn applying_after_edits_needs_the_text_it_was_made_for() {
        let apply = |target: &str, edited: &str| {
            let (_dir, store) = doc("Total: 10 units.\n\nCost: 20 dollars\nper unit.\n");
            let made = suggest(&store, &quote(target, None), "X").unwrap().value;
            fs::write(store.working_copy_path(), edited).unwrap();
            let result = apply_suggestion(&store, &made.id, false, AGENT);
            (result, store.read_working_copy().unwrap())
        };
        // The text is now elsewhere, exactly or but for whitespace.
        for (target, edited) in [
            ("20", "Total: 20 units.\n\nCost: 30 dollars\nper unit.\n"),
            ("dollars\nper", "Total: 10 dollars per unit.\n\nCost: 20.\n"),
            ("20", "Total: 20 dollars\nper unit.\n"),
        ] {
            let (result, after) = apply(target, edited);
            let message = assert_fails(result, ErrorKind::StaleAnchor);
            // Committing would attach the suggestion to that other text.
            assert!(!message.contains("commit first"), "{message}");
            assert!(!message.contains("commit and try again"), "{message}");
            assert!(message.contains("undo them"), "{message}");
            assert_eq!(after, edited);
        }
        // It was kept, with edits around it.
        for (target, edited, expected) in [
            (
                "20",
                "New.\n\nTotal: 15 units.\n\nPrice: 20 dollars\nper unit.\n",
                "New.\n\nTotal: 15 units.\n\nPrice: X dollars\nper unit.\n",
            ),
            (
                "dollars\nper",
                "Total: 10 units.\n\nPrice: 20 dollars per unit.\n",
                "Total: 10 units.\n\nPrice: 20 X unit.\n",
            ),
        ] {
            let (result, after) = apply(target, edited);
            result.unwrap();
            assert_eq!(after, expected);
        }
    }

    #[test]
    fn suggestions_apply_one_after_another_without_committing() {
        // Each suggestion is the text, which occurrence, and the replacement.
        type Edit<'a> = (&'a str, Option<usize>, &'a str);
        let cases: [(&str, &[Edit], &str); 7] = [
            (
                "Cost is 20.\n",
                &[("is", None, "was"), ("20", None, "30")],
                "Cost was 30.\n",
            ),
            (
                "Cost is 20.\n",
                &[
                    ("20", None, "30"),
                    ("is", None, "was"),
                    ("Cost", None, "It"),
                ],
                "It was 30.\n",
            ),
            // The first one adds a copy of the second one's text.
            (
                "A 10, B 20.\n",
                &[("10", None, "20"), ("20", None, "30")],
                "A 20, B 30.\n",
            ),
            // There were copies already.
            (
                "a 5 b 5\n",
                &[("a", None, "xyz"), ("5", Some(2), "6")],
                "xyz 5 b 6\n",
            ),
            // The last deletion removes the line.
            (
                "x\n\na b\nc\n",
                &[("a", None, ""), ("b", None, ""), ("c", None, "d")],
                "x\n\nd\n",
            ),
            // What the first one leaves isn't canonical.
            (
                "a b\nc\n",
                &[("b", None, ""), ("a", None, "x"), ("c", None, "y")],
                "x \ny\n",
            ),
            (
                "é is 20\n",
                &[("is", None, "costs\r\n"), ("20", None, "30")],
                "é costs\r\n 30\n",
            ),
        ];
        for (text, edits, expected) in cases {
            let (_dir, store) = doc(text);
            let made: Vec<String> = edits
                .iter()
                .map(|(text, n, new)| suggest(&store, &quote(text, *n), new).unwrap().value.id)
                .collect();
            for id in &made {
                apply_suggestion(&store, id, false, AGENT).unwrap();
            }
            assert_eq!(store_text(&store), expected);
        }
    }

    #[test]
    fn applied_suggestions_only_count_while_they_are_in_the_file() {
        const TWICE: &str = "- Pay 20 now.\n- Pay 20 now.\n";
        const COSTS: &str = "A costs 10\nB costs 20\n";
        type Edit<'a> = (&'a str, Option<usize>, &'a str);
        let cases: [(&str, Edit, Edit, &str, Option<&str>); 6] = [
            // Undone.
            (
                "Cost is 20.\n",
                ("is", None, "was"),
                ("20", None, "30"),
                "Cost is 20.\n",
                Some("Cost is 30.\n"),
            ),
            // Edited after it.
            (
                "Cost is 20.\n",
                ("is", None, "was"),
                ("20", None, "30"),
                "Cost was 25.\n\nTax was 20.\n",
                None,
            ),
            (
                TWICE,
                ("Pay 20 now", Some(1), "Fee"),
                ("20", Some(2), "30"),
                "- Fee.\n- Rent is due.\n- Pay 20 now.\n",
                None,
            ),
            // Undone, and then the text of the second one was removed.
            (
                TWICE,
                ("Pay 20 now", Some(1), "Fee"),
                ("20", Some(2), "30"),
                "- Pay 20 now.\n- Rent is due.\n",
                None,
            ),
            (
                TWICE,
                ("Pay 20 now", Some(1), "Fee"),
                ("20", Some(2), "30"),
                "- Pay 20 now.\n",
                None,
            ),
            // What was between two texts was removed.
            (
                COSTS,
                ("B", None, "A"),
                ("20", None, "30"),
                "A costs 20\n",
                None,
            ),
        ];
        for (text, first, second, edited, expected) in cases {
            let (_dir, store) = doc(text);
            let make = |(text, n, new): Edit| suggest(&store, &quote(text, n), new).unwrap().value;
            let (first, second) = (make(first), make(second));
            apply_suggestion(&store, &first.id, false, AGENT).unwrap();
            fs::write(store.working_copy_path(), edited).unwrap();
            let result = apply_suggestion(&store, &second.id, false, AGENT);
            assert_eq!(result.is_ok(), expected.is_some(), "{edited}");
            assert_eq!(store_text(&store), expected.unwrap_or(edited));
        }
    }

    /// As the editor does: with offsets in the working copy, but naming `HEAD`.
    #[test]
    fn suggestions_made_on_uncommitted_text_are_not_taken_for_ones_on_head() {
        for (text, first, new, edited, line) in [
            // The offsets don't fit HEAD, but it has the same text elsewhere.
            (
                "- Pay 20.\n- Fee.\n",
                quote("Fee", None),
                "Pay 20",
                "- Pay 20.\n- Pay 20.\n",
                2,
            ),
            // They fit another copy in HEAD.
            (
                "- Pay 20.\n- Pay 20.\n- Pay 20.\n- End.\n",
                quote("- Pay 20.", Some(1)),
                "",
                "- Pay 20.\n- Pay 20.\n- End.\n",
                2,
            ),
        ] {
            let (_dir, store) = doc(text);
            let first = suggest(&store, &first, new).unwrap().value;
            let second = suggest(&store, &quote("20", Some(1)), "30").unwrap().value;
            apply_suggestion(&store, &first.id, false, AGENT).unwrap();
            assert_eq!(store_text(&store), edited);

            let line_start: usize = edited
                .split_inclusive('\n')
                .take(line - 1)
                .map(str::len)
                .sum();
            let start = line_start + "- Pay ".len();
            let head = store.read_head().unwrap().unwrap();
            let anchor = verso_core::anchor::build_anchor(edited, &head, start, start + 2);
            let mut records = store.read_comments().unwrap();
            let made = records.iter_mut().find(|r| r["id"] == second.id.as_str());
            let made = made.unwrap();
            made["anchor"] = serde_json::to_value(&anchor).unwrap();
            made["created_at"] = json!(now_iso8601());
            made["status"] = json!("pending");
            store.append_comment(&made.to_string()).unwrap();

            let result = apply_suggestion(&store, &second.id, false, AGENT);
            assert_fails(result, ErrorKind::Ambiguous);
            assert_eq!(store_text(&store), edited);
        }
    }

    /// The space after the text is not in the canonical text, where only the other
    /// `Todo` is followed by one.
    #[test]
    fn a_copy_is_never_replaced_when_a_trailing_space_is_the_context() {
        let head = "Intro.\n\nTodo list for later.\n";
        let (_dir, store) = doc(head);
        let made = suggest(&store, &quote("Todo", None), "DONE").unwrap().value;
        let mut record = store.read_comments().unwrap().pop().unwrap();
        record["anchor"]["start"] = json!(0);
        record["anchor"]["end"] = json!(4);
        record["anchor"]["prefix"] = json!("");
        record["anchor"]["suffix"] = json!(" ");
        store.append_comment(&record.to_string()).unwrap();
        let edited = format!("Todo \n\n{head}");
        store.overwrite_working_copy(&edited).unwrap();

        apply_suggestion(&store, &made.id, false, AGENT).unwrap();
        let after = store.read_working_copy().unwrap();
        assert_eq!(after, format!("DONE \n\n{head}"));
    }

    /// Its offsets fit `HEAD`, but could be for a text with other line endings, and its
    /// time could be from another clock. Only the context can tell.
    #[test]
    fn copies_with_the_same_context_are_not_told_apart_by_offsets() {
        let apply_both = |text: &str, target: AnchorTarget| {
            let (_dir, store) = doc(text);
            let first = suggest(&store, &quote("End", None), "Done").unwrap().value;
            let second = suggest(&store, &target, "30").unwrap().value;
            apply_suggestion(&store, &first.id, false, AGENT).unwrap();
            let result = apply_suggestion(&store, &second.id, false, AGENT);
            (result, store_text(&store))
        };
        let (result, after) = apply_both("Pay 20.\n\nPay 20.\n\nEnd.\n", quote("20", Some(2)));
        let message = assert_fails(result, ErrorKind::Ambiguous);
        assert!(message.contains("commit first"), "{message}");
        assert_eq!(after, "Pay 20.\n\nPay 20.\n\nDone.\n");
        let (result, after) = apply_both("Pay 20.\n\nGet 20.\n\nEnd.\n", quote("20", Some(2)));
        result.unwrap();
        assert_eq!(after, "Pay 20.\n\nGet 30.\n\nDone.\n");
    }

    /// Records of suggestions on `text` that replace each of `targets` with `x`.
    fn records_on(text: &str, targets: &[&str]) -> Vec<serde_json::Value> {
        let record = |target: &&str| {
            let start = text.find(target).unwrap();
            let end = start + target.len();
            json!({
                "type": "suggestion",
                "status": "accepted",
                "replacement": "x",
                "created_at": "2026-01-01T00:00:00.000Z",
                "applied_at": "2026-01-01T00:00:01.000Z",
                "anchor": verso_core::anchor::build_anchor(text, "rev", start, end),
            })
        };
        targets.iter().map(record).collect()
    }

    #[test]
    fn text_with_a_copy_where_it_was_not_is_not_found() {
        // The replacement has the same text and context as the target.
        let text = "Fee.\n\nPay 20.\n";
        let mut records = records_on(text, &["Fee", "20"]);
        let target = records.pop().unwrap();
        let find = |records: &[serde_json::Value], now: &str| match span_after_applied(
            text, records, &target, now,
        ) {
            Some(AfterApplied::At(at)) => Some(at),
            _ => None,
        };
        assert_eq!(find(&records, "x.\n\nPay 20.\n"), Some(8..10));
        records[0]["replacement"] = json!("Pay 20");
        assert_eq!(find(&records, "Pay 20.\n\nPay 20.\n"), None);
    }

    #[test]
    fn replaying_applied_suggestions_is_bounded() {
        // Each is `w0000`, and so on, in its own paragraph.
        const COUNT: usize = 1_000;
        let text_of = |word: &dyn Fn(usize) -> String, padding: usize| {
            let words: Vec<String> = (0..COUNT).map(word).collect();
            format!("{}\n\n{}\n", words.join("\n\n"), "z".repeat(padding))
        };
        let word = |n: usize| format!("w{n:04}");
        let one = records_on("w\n", &["w"]).remove(0);
        let records: Vec<_> = (0..COUNT)
            .map(|n| {
                let mut record = one.clone();
                let anchor = Anchor {
                    rev: "rev".to_string(),
                    start: n * 7,
                    end: n * 7 + 5,
                    exact: word(n),
                    prefix: String::new(),
                    suffix: String::new(),
                };
                record["anchor"] = serde_json::to_value(anchor).unwrap();
                record
            })
            .collect();
        let (target, applied) = records.split_first().unwrap();
        for (padding, found) in [(1, true), (100_000, false)] {
            let text = text_of(&word, padding);
            let now = text_of(&|n| if n == 0 { word(0) } else { "x".into() }, padding);
            let at = span_after_applied(&text, applied, target, &now);
            assert_eq!(
                matches!(at, Some(AfterApplied::At(at)) if at == (0..5)),
                found
            );
        }
    }

    #[test]
    fn selected_whitespace_that_is_gone_is_not_replaced() {
        // Deleting `b` leaves a space that isn't there in canonical form.
        let text = "x y\n\na b\n";
        let mut records = records_on(text, &["b", " b"]);
        let mut target = records.pop().unwrap();
        records[0]["replacement"] = json!("");
        let at = text.rfind(' ').unwrap();
        let anchor = verso_core::anchor::build_anchor(text, "rev", at, at + 1);
        target["anchor"] = serde_json::to_value(anchor).unwrap();
        assert!(span_after_applied(text, &records, &target, "x y\n\na\n").is_none());

        let raw = "e\u{301}   \r\n";
        let canonical = canon::canonicalize(raw);
        assert_eq!(canonical, "é  \n");
        assert_eq!(span_in_file(&canonical, raw, 0..3), None);
        assert_eq!(span_in_file(&canonical, raw, 0..2), Some(0..3));
    }

    #[test]
    fn deleting_a_first_line_after_a_byte_order_mark_removes_the_line() {
        for (raw, expected) in [
            ("\u{feff}e\u{301}\r\nTwo\r\n", "\u{feff}Two\r\n"),
            ("\u{feff}é\nTwo\n", "\u{feff}Two\n"),
        ] {
            let (_dir, store) = doc("é\nTwo\n");
            let made = suggest(&store, &quote("é", None), "").unwrap().value;
            fs::write(store.working_copy_path(), raw).unwrap();
            apply_suggestion(&store, &made.id, false, AGENT).unwrap();
            assert_eq!(store_text(&store), expected);
        }
    }

    const ONLY_IF_APPLIED: &str = "if they are all from applied suggestions, commit first; \
                                   otherwise undo them";

    #[test]
    fn after_undoing_one_applied_suggestion_others_need_a_commit() {
        let text = "Intro.\n\nCost is 20.\n";
        let (_dir, store) = doc(text);
        let [undone, first, second] = [("Intro", "Start"), ("is", "was"), ("20", "30")]
            .map(|(old, new)| suggest(&store, &quote(old, None), new).unwrap().value.id);
        apply_suggestion(&store, &undone, false, AGENT).unwrap();
        fs::write(store.working_copy_path(), text).unwrap();
        apply_suggestion(&store, &first, false, AGENT).unwrap();
        let result = apply_suggestion(&store, &second, false, AGENT);
        let message = assert_fails(result, ErrorKind::StaleAnchor);
        assert!(message.contains(ONLY_IF_APPLIED), "{message}");
        assert_eq!(store_text(&store), "Intro.\n\nCost was 20.\n");

        commit(&store, None, AGENT).unwrap();
        apply_suggestion(&store, &second, false, AGENT).unwrap();
        assert_eq!(store_text(&store), "Intro.\n\nCost was 30.\n");
    }

    #[test]
    fn times_are_compared_as_instants() {
        let text = "a\n\nb\n";
        let mut records = records_on(text, &["a", "b"]);
        let target = records.pop().unwrap();
        // It was made at midnight UTC. As strings, these compare the other way.
        let mut find = |applied_at: &str| {
            records[0]["created_at"] = json!("2025-01-01T00:00:00Z");
            records[0]["applied_at"] = json!(applied_at);
            span_after_applied(text, &records, &target, "x\n\nb\n")
        };
        let after = find("2025-12-31T22:00:01-02:00");
        assert!(matches!(after, Some(AfterApplied::At(at)) if at == (3..4)));
        let before = find("2026-01-01T01:00:00+02:00");
        assert!(matches!(before, Some(AfterApplied::MadeLater)));
        assert!(find("yesterday").is_none());
    }

    #[test]
    fn a_suggestion_made_after_another_was_applied_needs_a_commit() {
        let (_dir, store) = doc("Cost was 30.\n");
        let first = suggest(&store, &quote("was", None), "is").unwrap().value;
        apply_suggestion(&store, &first.id, false, AGENT).unwrap();
        let second = suggest(&store, &quote("30", None), "40").unwrap().value;
        let result = apply_suggestion(&store, &second.id, false, AGENT);
        let message = assert_fails(result, ErrorKind::StaleAnchor);
        assert!(message.contains("commit first"), "{message}");
        assert!(!message.contains("suggest again"), "{message}");
        assert_eq!(store_text(&store), "Cost is 30.\n");

        // After other edits, committing could attach it to other text.
        fs::write(store.working_copy_path(), "Cost had 30.\n").unwrap();
        let result = apply_suggestion(&store, &second.id, false, AGENT);
        let message = assert_fails(result, ErrorKind::StaleAnchor);
        assert!(message.contains(ONLY_IF_APPLIED), "{message}");

        commit_text(&store, "Cost is 30.\n");
        apply_suggestion(&store, &second.id, false, AGENT).unwrap();
        assert_eq!(store_text(&store), "Cost is 40.\n");
    }

    #[test]
    fn a_replacement_that_is_not_canonical_does_not_lead_to_another_copy() {
        for (text, (first, new), second, edited) in [
            ("b\na\n", ("b", "a\r\rb"), "a", "a\r\rb\na\n"),
            // Not by this version, but it can be synced.
            (
                "- Tea\n- Café\n",
                ("Tea", "Cafe\u{301}"),
                "Café",
                "- Cafe\u{301}\n- Café\n",
            ),
        ] {
            let (_dir, store) = doc(text);
            let first = suggest(&store, &quote(first, None), new).unwrap().value;
            let second = suggest(&store, &quote(second, None), "X").unwrap().value;
            let mut made = store.read_comments().unwrap().remove(0);
            assert_eq!(made["id"], first.id.as_str());
            made["replacement"] = json!(new);
            store.append_comment(&made.to_string()).unwrap();
            apply_suggestion(&store, &first.id, false, AGENT).unwrap();
            assert_eq!(store_text(&store), edited);
            apply_suggestion(&store, &second.id, false, AGENT).unwrap_err();
            assert_eq!(store_text(&store), edited);
        }
    }

    #[test]
    fn a_suggestion_applied_on_another_machine_is_not_in_the_file() {
        let (_dir, store) = doc("- Pay 20 now.\n- Pay 20 now.\n");
        let first = suggest(&store, &quote("Pay 20 now", Some(1)), "Fee").unwrap();
        let second = suggest(&store, &quote("20", Some(2)), "30").unwrap().value;
        let mut synced = store.read_comments().unwrap().remove(0);
        assert_eq!(synced["id"], first.value.id.as_str());
        synced["status"] = json!("accepted");
        synced["applied_at"] = json!("2026-01-01T00:00:00.000Z");
        store.append_comment(&synced.to_string()).unwrap();
        let edited = "- Pay 20 now.\n";
        fs::write(store.working_copy_path(), edited).unwrap();
        let result = apply_suggestion(&store, &second.id, false, AGENT);
        assert_fails(result, ErrorKind::Ambiguous);
        assert_eq!(store_text(&store), edited);
    }

    #[test]
    fn applying_changes_only_the_replaced_text() {
        for (raw, target, expected) in [
            // Decomposed, next to it, elsewhere, and in it.
            (
                "Cafe\u{301} 20 e\u{301}.\r\n\r\nu\u{308}\r\n",
                "20",
                "Cafe\u{301} X e\u{301}.\r\n\r\nu\u{308}\r\n",
            ),
            (
                "e\u{301} cafe\u{301} a\r\ne\u{301}\r\n",
                "café",
                "e\u{301} X a\r\ne\u{301}\r\n",
            ),
            ("e\u{301}20\r\nb\r\n", "20", "e\u{301}X\r\nb\r\n"),
            // Hangul, and marks in another order.
            (
                "\u{1112}\u{1161}\u{11ab} 20 q\u{307}\u{323}\r\n",
                "20",
                "\u{1112}\u{1161}\u{11ab} X q\u{307}\u{323}\r\n",
            ),
            // A character that canonicalization splits in two.
            ("\u{958} 20\r\n", "20", "\u{958} X\r\n"),
            // A byte order mark, and spaces and blank lines that aren't kept.
            (
                "\u{feff}20 \t\r\n\r\n\r\n\r\n\r\ne\u{301}\r\n",
                "20",
                "\u{feff}X \t\r\n\r\n\r\n\r\n\r\ne\u{301}\r\n",
            ),
        ] {
            let (_dir, store) = doc(&canon::canonicalize(raw));
            let made = suggest(&store, &quote(target, None), "X").unwrap().value;
            fs::write(store.working_copy_path(), raw).unwrap();
            apply_suggestion(&store, &made.id, false, AGENT).unwrap();
            assert_eq!(store_text(&store), expected, "{raw:?}");
        }
        // Lone `\r`s, where comparing lines finds the other `.`.
        let raw = "\r \r\n a20\r2020\r\n.\r\n\r.";
        let canonical = canon::canonicalize(raw);
        let last = canonical.rfind('.').unwrap();
        assert_eq!(span_in_file(&canonical, raw, last..last + 1), None);
        // Part of a character: there is no such range in the file.
        assert_eq!(span_in_file("\u{915}\u{93c}\n", "\u{958}\n", 0..3), None);
        assert_eq!(
            span_in_file("q\u{323}\u{307}\n", "q\u{307}\u{323}\n", 0..3),
            None
        );
    }

    #[test]
    fn a_token_is_looked_up_without_a_working_copy() {
        let (_dir, store) = doc("One.\n");
        let one = token(&store, 0);
        fs::remove_file(store.working_copy_path()).unwrap();
        let unknown = AnchorTarget::Token("deadbeef".into());
        let message = assert_fails(suggest(&store, &unknown, "x"), ErrorKind::NoMatch);
        assert!(message.contains("no block has the token"), "{message}");
        suggest(&store, &one, "x").unwrap();
    }

    #[test]
    fn comments_and_suggestions_have_the_same_targets() {
        let (_dir, store) = doc("One\ntwo three.\n\nFour.\n");
        for target in [
            AnchorTarget::Line(2),
            token(&store, 0),
            quote("two", None),
            quote("One two", None),
        ] {
            let suggested = suggest(&store, &target, "x").unwrap().value.anchor;
            let new = NewComment {
                target: Some(target),
                ..on_line(1)
            };
            assert_eq!(comment(&store, new).unwrap().value.anchor, suggested);
        }
    }

    #[test]
    fn a_quote_that_is_not_there_lists_the_closest_blocks() {
        const LONG: &str = "Revenue grew 40% last year, mostly from\nnew customers in the north.";
        let (_dir, store) = doc(&format!("# Report\n\n{LONG}\n\n- Costs fell.\n- Zebras.\n"));
        let revenue = || (3, LONG.to_string());
        let costs = || (6, "Costs fell.".to_string());
        for (text, closest) in [
            ("Revenue grew 45% last year", vec![revenue()]),
            ("mostly from old customers", vec![revenue()]),
            ("REVENUE GREW", vec![revenue()]),
            // Only the part that differs.
            ("# Report\n\nRevenue grew 45% last year", vec![revenue()]),
            // Each part is there, but not next to each other.
            ("- Costs fell.\n- Revenue grew", vec![revenue(), costs()]),
            // Longer than the block.
            ("Costs fell. A lot, too.", vec![costs()]),
            ("Something else entirely", vec![]),
            ("***", vec![]),
        ] {
            let new = quoting(text);
            let result = comment(&store, new);
            let (message, mut places) = assert_no_target(&store, result, ErrorKind::NoMatch);
            places.sort();
            assert_eq!(places, closest, "{text}");
            assert_eq!(
                message.contains("the closest text is:\n  ["),
                !closest.is_empty()
            );
            let result = suggest(&store, &quote(text, Some(1)), "x");
            assert_no_target(&store, result, ErrorKind::NoMatch);
        }
        // The closest first, and at most 5.
        let lines: Vec<String> = (0..9).map(|n| format!("- The item called {n}")).collect();
        let (_dir, store) = doc(&format!("{}\n- The item called ten\n", lines.join("\n")));
        let result = comment(&store, quoting("item called tan"));
        let (_, places) = assert_no_target(&store, result, ErrorKind::NoMatch);
        assert_eq!(places.len(), 5);
        assert_eq!(places[0].0, 10);
    }

    #[test]
    fn a_quote_in_several_places_lists_them() {
        let (_dir, store) = doc("a b c\n\na\nb\n\n[a]: b\n[x a\nb]: c\n");
        // An exact match is preferred to those that differ in whitespace.
        suggest(&store, &quote("a b", None), "x").unwrap();

        let (_dir, store) = doc("One a\nb. A a  b.\n");
        let result = suggest(&store, &quote("a b", None), "x");
        let (message, places) = assert_no_target(&store, result, ErrorKind::Ambiguous);
        assert!(
            message.contains("matches 2 places in HEAD, ignoring"),
            "{message}"
        );
        let AnchorTarget::Token(block) = token(&store, 0) else {
            unreachable!()
        };
        let line = format!("\n  2. [{block}] line 2: b. A [a  b].");
        assert!(message.contains(&line), "{message}");
        assert_eq!(places[0], (1, "One [a\\nb]. A a  b.".to_string()));
        let second = suggest(&store, &quote("a b", Some(2)), "x").unwrap().value;
        assert_eq!(second.original(), "a  b");
        let result = suggest(&store, &quote("a b", Some(3)), "x");
        assert_fails(result, ErrorKind::InvalidInput);
    }

    #[test]
    fn an_outdated_token_writes_nothing() {
        let (_dir, store) = doc("One.\n\nSame.\n\nSame.\n");
        let (one, same) = (token(&store, 0), token(&store, 2));
        commit_text(&store, "One!\n\nSame.\n\nSame.\n\nSame.\n");
        for (target, kind, lines) in [
            (&one, ErrorKind::NoMatch, vec![]),
            (&same, ErrorKind::Ambiguous, vec![3, 5, 7]),
            (&AnchorTarget::Token("x".into()), ErrorKind::NoMatch, vec![]),
        ] {
            let new = NewComment {
                target: Some(target.clone()),
                ..on_line(1)
            };
            let (_, places) = assert_no_target(&store, comment(&store, new), kind);
            assert_eq!(places.iter().map(|p| p.0).collect::<Vec<_>>(), lines);
            let result = suggest(&store, target, "x");
            let (message, _) = assert_no_target(&store, result, kind);
            assert!(message.contains("verso read --anchors"), "{message}");
        }
    }

    #[test]
    fn a_token_from_uncommitted_text_is_not_for_suggestions() {
        let (_dir, store) = doc("The first draft.\n\nTwo.\n");
        fs::write(store.working_copy_path(), "The final draft.\n\nTwo.\n").unwrap();
        let result = suggest(&store, &token(&store, 0), "x");
        let (message, places) = assert_no_target(&store, result, ErrorKind::DirtyWorkingCopy);
        assert!(message.contains("commit first"), "{message}");
        assert_eq!(places, [(1, "The first draft.".to_string())]);
        // An unchanged block can still have one.
        suggest(&store, &token(&store, 1), "2.").unwrap();
    }

    /// `verso serve` refuses a suggestion on such a copy. Here it is always on HEAD's text.
    #[test]
    fn a_suggestion_is_on_the_committed_text_when_there_is_an_uncommitted_copy() {
        let head = "Intro.\n\nThe cost is 10.\n";
        let (_dir, store) = doc(head);
        let copied = format!("The cost is 10.\n\n{head}\nThe cost is 10.\n");
        fs::write(store.working_copy_path(), copied).unwrap();
        for target in [quote("10", None), AnchorTarget::Line(3)] {
            suggest(&store, &target, "20").unwrap();
            let made = store.read_comments().unwrap().pop().unwrap();
            let anchor: Anchor = serde_json::from_value(made["anchor"].clone()).unwrap();
            assert!(reanchor::anchor_fits(head, &anchor), "{anchor:?}");
        }
    }

    #[test]
    fn suggestions_cannot_include_code_fences() {
        let (_dir, store) = doc("One.\n\n```sh\nrun\n```\n\nTwo.\n");
        for text in [
            "sh",
            "One.\n\n```sh\nrun",
            "run\n```\n\nTwo",
            "One. ```sh run ``` Two.",
        ] {
            let result = suggest(&store, &quote(text, None), "x");
            let (message, _) = assert_no_target(&store, result, ErrorKind::InvalidInput);
            assert!(message.contains("code fence"), "{text}: {message}");
        }
        suggest(&store, &quote("run", None), "x").unwrap();
    }

    #[test]
    fn a_suggestion_for_another_revision_is_stale() {
        let (_dir, store) = doc("one\n");
        let id = create_suggestion(&store, &AnchorTarget::Line(1), "ONE", None, AGENT)
            .unwrap()
            .value
            .id;
        let mut stored = store.read_comments().unwrap().remove(0);
        stored["anchor"]["rev"] = json!("a".repeat(64));
        store.append_comment(&stored.to_string()).unwrap();
        let stale = ErrorKind::StaleAnchor;
        assert_fails(apply_suggestion(&store, &id, false, AGENT), stale);
    }

    #[test]
    fn an_edit_made_meanwhile_is_reported() {
        let (_dir, store) = doc("one\n");
        let id = create_suggestion(&store, &AnchorTarget::Line(1), "ONE", None, AGENT)
            .unwrap()
            .value
            .id;
        let edit = outside_edit::before_next_write("one\n\ntwo\n");
        let changed = ErrorKind::WorkingCopyChanged;
        assert_fails(apply_suggestion(&store, &id, false, AGENT), changed);
        drop(edit);

        // A commit records what it read, and says the file has moved on.
        fs::write(store.working_copy_path(), "three\n").unwrap();
        let _edit = outside_edit::before_next_write("four\n");
        let outcome = commit(&store, None, AGENT).unwrap();
        assert!(outcome.value.committed && outcome.value.changed_meanwhile);
    }

    #[test]
    fn malformed_arguments_are_invalid_input() {
        let (_dir, store) = doc("one\n\n```\ncode\n```\n");
        let invalid = ErrorKind::InvalidInput;
        // Out of range, blank, and a code fence.
        for line in [0, 9, 2, 3] {
            let result = create_suggestion(&store, &AnchorTarget::Line(line), "x", None, AGENT);
            assert_fails(result, invalid);
        }
        for line in [0, 9, 2] {
            assert_fails(comment(&store, on_line(line)), invalid);
        }
        // Spaces only, which canonicalization keeps as a line break.
        let (_dir, spaces) = doc("one\n   \ntwo\n");
        assert_fails(comment(&spaces, on_line(2)), invalid);
        assert_fails(comment(&store, quoting(" ")), invalid);
        assert_fails(apply_suggestion(&store, "abc", false, AGENT), invalid);
        let malformed = [
            NewComment {
                author: Some("nobody"),
                ..on_line(1)
            },
            NewComment {
                timestamp: Some("yesterday"),
                ..on_line(1)
            },
            NewComment {
                reply_to: Some("0123456789abcdef"),
                ..on_line(1)
            },
        ];
        for new in malformed {
            assert_fails(comment(&store, new), invalid);
        }
        let agent = Agent(Some(OsStr::new("a\nb")));
        assert_fails(add_comment(&store, on_line(1), agent), invalid);
        // An agent name isn't looked at if nothing is recorded.
        assert!(!commit(&store, None, agent).unwrap().value.committed);
    }

    /// The identity comes from the environment, which the other tests share,
    /// so this runs itself again in a process without one.
    #[test]
    fn writing_needs_an_author() {
        const DOC: &str = "VERSO_TEST_DOC_WITHOUT_AUTHOR";
        if let Some(path) = std::env::var_os(DOC) {
            let store = open(Path::new(&path)).unwrap();
            assert_fails(comment(&store, on_line(1)), ErrorKind::NoAuthor);
            return;
        }
        let (dir, store) = doc("one\n");
        let config = Config {
            author: None,
            ..store.read_config().unwrap()
        };
        store.write_config(&config).unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "ops::tests::writing_needs_an_author"])
            .current_dir(dir.path())
            .env(DOC, store.working_copy_path())
            .env("HOME", dir.path())
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            // Not the directory itself: git would then look above it.
            .env("GIT_CEILING_DIRECTORIES", dir.path().parent().unwrap())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("GIT_DIR")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("VERSO_AUTHOR_NAME")
            .env_remove("VERSO_AUTHOR_EMAIL")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{out:?}"
        );
    }

    #[test]
    fn other_failures_have_no_kind_of_their_own() {
        let (_dir, store) = doc("one\n");
        fs::remove_file(store.working_copy_path()).unwrap();
        assert_fails(commit(&store, None, AGENT), ErrorKind::Other);
    }

    #[test]
    fn anchor_state_is_reported_for_what_is_open() {
        let (_dir, store) = doc("one\n\ntwo\n");
        let added = comment(&store, on_line(1)).unwrap().value;
        // Nothing is stored for an anchor that never moved.
        let stored = store.read_comments().unwrap().remove(0);
        assert_eq!(stored.get("anchor_state"), None);
        let listed = |id: &str| {
            let comments = list_comments(&store, true).unwrap();
            let comments = serde_json::to_value(comments.value).unwrap();
            let mut comments = comments.as_array().unwrap().iter();
            comments.find(|c| c["id"] == id).unwrap().clone()
        };
        assert_eq!(added.anchor_state, Some(AnchorState::Attached));
        assert_eq!(listed(&added.id)["anchor_state"], "attached");

        let resolved = resolve_comment(&store, &added.id, AGENT).unwrap().value;
        assert_eq!(resolved.anchor_state, None);
        assert_eq!(listed(&added.id)["anchor_state"], json!(null));

        // Nor is a state from before it was resolved claimed. The CLI shows it.
        let mut stale = stored.clone();
        stale["id"] = json!("5a5a5a5a5a5a5a5a");
        stale["anchor_state"] = json!("stale");
        store.append_comment(&stale.to_string()).unwrap();
        assert_eq!(listed("5a5a5a5a5a5a5a5a")["anchor_state"], "stale");
        stale["status"] = json!("resolved");
        store.append_comment(&stale.to_string()).unwrap();
        assert_eq!(listed("5a5a5a5a5a5a5a5a")["anchor_state"], json!(null));
        let comments = list_comments(&store, true).unwrap().value;
        assert_eq!(comments[1].stored_anchor_state, AnchorState::Stale);

        let suggested = create_suggestion(&store, &AnchorTarget::Line(3), "TWO", None, AGENT)
            .unwrap()
            .value;
        assert_eq!(suggested.anchor_state, Some(AnchorState::Attached));
        let applied = apply_suggestion(&store, &suggested.id, true, AGENT).unwrap();
        assert_eq!(applied.value.suggestion.anchor_state, None);
    }

    /// [`accept_suggestion`] commits nothing that another program writes
    /// meanwhile, and leaves no trace when it fails.
    #[test]
    fn accepting_commits_only_the_suggestion() {
        let (_dir, store) = doc("one\n\ntwo\n");
        let target = AnchorTarget::Line(1);
        let made = create_suggestion(&store, &target, "ONE", None, AGENT).unwrap();
        let id = made.value.id;
        let head = store.read_head().unwrap();
        let unchanged = || {
            assert_eq!(store.read_head().unwrap(), head);
            let suggestions = list_suggestions(&store, false).unwrap().value;
            assert_eq!(suggestions.len(), 1);
        };

        {
            let _guard = outside_edit::before_next_write("one\n\ntwo and more\n");
            let result = accept_suggestion(&store, &id, None, AGENT);
            assert_fails(result, ErrorKind::WorkingCopyChanged);
        }
        unchanged();
        let text = store.read_working_copy().unwrap();
        assert_eq!(text, "one\n\ntwo and more\n");
        fs::write(store.working_copy_path(), "one\n\ntwo\n").unwrap();

        // HEAD can't be written, after the file was.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let set_mode = |store: &Store, mode| {
                fs::set_permissions(store.verso_dir(), fs::Permissions::from_mode(mode)).unwrap();
            };
            let before = "one\r\n\r\ntwo\r\n";
            fs::write(store.working_copy_path(), before).unwrap();
            let guard = outside_edit::before_each_write(move |store| set_mode(store, 0o500));
            let result = accept_suggestion(&store, &id, None, AGENT);
            drop(guard);
            set_mode(&store, 0o700);
            result.unwrap_err();
            unchanged();
            assert_eq!(store.read_working_copy().unwrap(), before);
        }

        let accepted = accept_suggestion(&store, &id, None, AGENT).unwrap().value;
        assert_eq!(store.read_working_copy().unwrap(), "ONE\n\ntwo\n");
        assert_eq!(
            store.read_head().unwrap(),
            Some(accepted.commit.unwrap().rev_id)
        );
    }

    #[test]
    fn accepting_a_suggestion_that_changes_nothing_is_recorded_in_the_index() {
        let (_dir, store) = doc("one\n");
        let made = create_suggestion(&store, &AnchorTarget::Line(1), "one", None, AGENT).unwrap();
        {
            let _guard = outside_edit::before_next_write("mine\n");
            let refused = accept_suggestion(&store, &made.value.id, None, AGENT);
            assert_fails(refused, ErrorKind::WorkingCopyChanged);
        }
        assert_eq!(list_suggestions(&store, false).unwrap().value.len(), 1);
        fs::write(store.working_copy_path(), "one\n").unwrap();

        let before = last_seen(&store);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let accepted = accept_suggestion(&store, &made.value.id, None, AGENT).unwrap();
        assert!(!accepted.value.commit.unwrap().committed);
        assert_eq!(accepted.value.suggestion.status, "accepted");
        assert_ne!(last_seen(&store), before);
    }

    #[test]
    fn applying_a_suggestion_reports_everything_it_did() {
        let (_dir, store) = doc("one\n\ntwo\n");
        let suggest = |line, text| {
            let created = create_suggestion(&store, &AnchorTarget::Line(line), text, None, AGENT);
            created.unwrap().value.id
        };
        let id = suggest(1, "ONE");
        let overlapping = suggest(1, "Uno");
        suggest(3, "TWO");

        let applied = apply_suggestion(&store, &id, true, AGENT).unwrap().value;
        let head = store.read_head().unwrap().unwrap();
        assert_eq!(applied.suggestion.status, "accepted");
        assert_eq!(applied.suggestion.applied_in_rev.as_ref(), Some(&head));
        assert_eq!(applied.commit.unwrap().rev_id, head);
        assert_eq!(applied.not_applicable, [overlapping]);

        let status = status(&store).unwrap().value;
        assert_eq!((status.head, status.modified), (head, false));
        assert_eq!(status.accepted_suggestions, 1);
        assert_eq!(status.pending_suggestions, 1);
    }

    /// Store a pending suggestion on `HEAD` with the offsets of `exact` in `text`, as
    /// the browser does, where `text` is the file as it is.
    fn suggest_at(store: &Store, id: &str, text: &str, (exact, new): (&str, &str)) {
        let at = text.find(exact).unwrap();
        let start = text[..at].chars().count();
        let record = json!({
            "id": id, "type": "suggestion", "contributor": "ann",
            "created_at": "2025-01-01T00:00:00.000Z",
            "last_modified": "2025-01-01T00:00:00.000Z",
            "anchor": {"rev": store.read_head().unwrap().unwrap(),
                       "start": start, "end": start + exact.chars().count(),
                       "exact": exact, "prefix": "", "suffix": ""},
            "replacement": new, "status": "pending",
            "applied_at": null, "applied_in_rev": null
        });
        store.append_comment(&record.to_string()).unwrap();
    }

    /// The browser's offsets are for the file, and the CLI's for the canonical text.
    #[test]
    fn overlaps_are_found_in_the_same_text() {
        for (lines, exact, other, overlaps) in [
            // The offsets overlap, but not the texts.
            (4, "Beta", "Alpha", false),
            // The other way around.
            (10, "Alpha", "Alpha", true),
            (10, "Alpha Beta", "Beta", true),
        ] {
            let head = format!("{}Alpha Beta\n", "1\n".repeat(lines));
            let file = head.replace('\n', "\r\n");
            for (applied_in, other_in) in [(&head, &file), (&file, &head)] {
                let (_dir, store) = doc(&head);
                store.overwrite_working_copy(&file).unwrap();
                suggest_at(&store, "aaaaaaaa", applied_in, (exact, "X"));
                suggest_at(&store, "bbbbbbbb", other_in, (other, "Y"));
                let applied = apply_suggestion(&store, "aaaaaaaa", false, AGENT).unwrap();
                let expected: &[&str] = if overlaps { &["bbbbbbbb"] } else { &[] };
                assert_eq!(applied.value.not_applicable, expected, "{exact} {other}");
            }
        }
    }

    /// An uncommitted edit can be in the context of only the applied one, and make it
    /// unclear where the other one is.
    #[test]
    fn overlaps_are_found_next_to_an_uncommitted_edit() {
        let line = "Fix teh big cat, and then make sure that all the other things are done. \
                    The very old plan stays.\n";
        let two = format!("{line}\nAlso teh dog.\n");
        // The longer one's context reaches the word that is edited.
        for (head, other, overlaps) in [
            (line, quote("Fix teh", None), true),
            (&two, quote("teh", Some(1)), true),
            (&two, quote("teh", Some(2)), false),
        ] {
            for by_suggestion in [true, false] {
                let (_dir, store) = doc(head);
                let make = |target: &AnchorTarget| suggest(&store, target, "").unwrap().value.id;
                let id = make(&quote("teh big cat", None));
                let other = make(&other);
                if by_suggestion {
                    let edit = make(&quote("very ", None));
                    apply_suggestion(&store, &edit, false, AGENT).unwrap();
                } else {
                    let edited = head.replace("very", "quite");
                    store.overwrite_working_copy(&edited).unwrap();
                }
                let applied = apply_suggestion(&store, &id, false, AGENT).unwrap().value;
                let expected = if overlaps { vec![other] } else { vec![] };
                assert_eq!(applied.not_applicable, expected, "{by_suggestion}");
            }
        }
    }

    /// Another copy of the other one's text doesn't matter if this one is what was replaced.
    #[test]
    fn a_suggestion_on_repeated_text_overlaps_one_that_replaced_it() {
        let head = "DONE\n\nWrite teh intro for the new guide.\n\nDONE\n\nShip it.\n";
        for (occurrence, overlaps) in [(1, true), (2, false)] {
            let (_dir, store) = doc(head);
            let long = suggest(&store, &quote("DONE\n\nWrite teh", None), "Write the");
            let done = suggest(&store, &quote("DONE", Some(occurrence)), "Done");
            let edited = head.replace("new", "short");
            store.overwrite_working_copy(&edited).unwrap();
            let id = long.unwrap().value.id;
            let applied = apply_suggestion(&store, &id, false, AGENT).unwrap().value;
            let expected = if overlaps {
                vec![done.unwrap().value.id]
            } else {
                vec![]
            };
            assert_eq!(applied.not_applicable, expected, "{occurrence}");
        }
    }

    /// The browser makes the same anchor on a line that was inserted above one with the
    /// same beginning as on that one, so it isn't certain which it is for.
    #[test]
    fn a_suggestion_on_an_inserted_copy_does_not_overlap_the_original() {
        let line = "teh cat and the dog went out to buy some green and red apples and pears";
        let head = format!("{line} today.\n");
        let file = format!("{line} yesterday.\n{head}");
        let (_dir, store) = doc(&head);
        let whole = suggest(&store, &quote(head.trim_end(), None), "X");
        store.overwrite_working_copy(&file).unwrap();
        suggest_at(&store, "bbbbbbbb", &file, ("teh", "the"));
        let mut made = store.read_comments().unwrap().pop().unwrap();
        let rev = store.read_head().unwrap().unwrap();
        made["anchor"] = serde_json::to_value(build_anchor(&file, &rev, 0, 3)).unwrap();
        store.append_comment(&made.to_string()).unwrap();

        let applied = apply_suggestion(&store, &whole.unwrap().value.id, false, AGENT).unwrap();
        assert_eq!(store_text(&store), format!("{line} yesterday.\nX\n"));
        assert_eq!(applied.value.not_applicable, Vec::<String>::new());
    }

    /// `suggest_at`, with the context that the browser adds.
    fn suggest_in_context(store: &Store, id: &str, text: &str, (exact, new): (&str, &str)) {
        suggest_at(store, id, text, (exact, new));
        let mut made = store.read_comments().unwrap().pop().unwrap();
        assert_eq!(made["id"], id);
        let offset = |name: &str| made["anchor"][name].as_u64().unwrap() as usize;
        let rev = store.read_head().unwrap().unwrap();
        let anchor = build_anchor(text, &rev, offset("start"), offset("end"));
        made["anchor"] = serde_json::to_value(anchor).unwrap();
        store.append_comment(&made.to_string()).unwrap();
    }

    /// The applied one was made on the file, and the other one's offsets fit both texts.
    #[test]
    fn overlaps_are_found_between_uncommitted_edits() {
        let head = "A note.\n\nFix teh big cat, and then make sure that all the other things \
                    are done. The very old plan stays.\n\nAlso teh dog.\n";
        for (note, plan) in [("A", "quite"), ("B", "quite"), ("é", "quite"), ("é", "")] {
            let file = head.replacen('A', note, 1).replace("very", plan);
            let (_dir, store) = doc(head);
            store.overwrite_working_copy(&file).unwrap();
            suggest_in_context(&store, "aaaaaaaa", &file, ("teh big cat", "the big cat"));
            suggest_in_context(&store, "bbbbbbbb", head, ("teh", "the"));
            let applied = apply_suggestion(&store, "aaaaaaaa", false, AGENT).unwrap();
            assert_eq!(applied.value.not_applicable, ["bbbbbbbb"], "{note} {plan}");
        }
    }

    /// The space can only be found by its offsets, as there are others.
    #[test]
    fn a_deleted_line_overlaps_its_indentation() {
        let head = "a\n b c d e\nsome text\n";
        for (file, after, overlaps) in [
            ("A\n b c d e\nsome text\n", "A\nsome text\n", true),
            // The line isn't deleted, as it has more text now.
            (
                "a\n b c d e more\nsome text\n",
                "a\n  more\nsome text\n",
                false,
            ),
        ] {
            let (_dir, store) = doc(head);
            store.overwrite_working_copy(file).unwrap();
            suggest_in_context(&store, "aaaaaaaa", head, ("b c d e", ""));
            suggest_at(&store, "bbbbbbbb", head, (" ", "- "));
            let applied = apply_suggestion(&store, "aaaaaaaa", false, AGENT).unwrap();
            assert_eq!(store_text(&store), after);
            let expected: &[&str] = if overlaps { &["bbbbbbbb"] } else { &[] };
            assert_eq!(applied.value.not_applicable, expected, "{file}");
        }
    }

    /// What is deleted from the file is what is compared with the other suggestions.
    #[test]
    fn a_deleted_line_is_the_same_in_the_file_and_in_canonical_text() {
        for (head, file, other, after) in [
            ("b\nc\n", "b\u{a0}\nc\n", "\nc", "c\n"),
            ("b\nc\n", "b\rc\n", "\nc", "c\n"),
            ("b\nc\n", "\u{feff}b \t\r\nc\r\n", "\nc", "\u{feff}c\r\n"),
            ("a\n  b\n", "a\r\n  b", "  ", "a\r\n"),
            ("a\nb\n", "a\r\nb\r\n\r\n", "b\n", "a\r\n\r\n"),
        ] {
            let (_dir, store) = doc(head);
            store.overwrite_working_copy(file).unwrap();
            suggest_at(&store, "aaaaaaaa", head, ("b", ""));
            suggest_at(&store, "bbbbbbbb", head, (other, "X"));
            let applied = apply_suggestion(&store, "aaaaaaaa", false, AGENT).unwrap();
            let found = store.read_working_copy().unwrap();
            assert_eq!(found, after, "{file:?}");
            assert_eq!(applied.value.not_applicable, ["bbbbbbbb"], "{file:?}");
        }
    }

    /// The file has more spaces on the blank line than the canonical text.
    #[test]
    fn an_insertion_on_a_blank_line_overlaps_nothing_after_it() {
        let head = "a\n  \none two three\n";
        let (_dir, store) = doc(head);
        store
            .overwrite_working_copy(&head.replace("  \n", "        \n"))
            .unwrap();
        suggest_at(&store, "bbbbbbbb", head, ("one two", "X"));
        suggest_at(&store, "aaaaaaaa", head, ("a", "Y"));
        let mut blank = store.read_comments().unwrap().pop().unwrap();
        blank["anchor"]["start"] = json!(2);
        blank["anchor"]["end"] = json!(2);
        blank["anchor"]["exact"] = json!("");
        blank["anchor"]["suffix"] = json!("  \none");
        store.append_comment(&blank.to_string()).unwrap();
        let applied = apply_suggestion(&store, "aaaaaaaa", false, AGENT).unwrap();
        assert_eq!(applied.value.not_applicable, Vec::<String>::new());
    }

    /// Looking for each one in the whole text takes minutes.
    #[test]
    fn suggestions_elsewhere_are_ruled_out_fast() {
        let head = format!("{}Fix teh cat. Then teh dog.\n", "word\n".repeat(200_000));
        for file in [head.clone(), format!("New.\n{head}")] {
            let (dir, store) = doc(&head);
            store.overwrite_working_copy(&file).unwrap();
            suggest_at(&store, "aaaaaaaa", &head, ("Fix teh cat", "X"));
            suggest_at(&store, "bbbbbbbb", &head, ("teh cat", "Y"));
            suggest_at(&store, "cccccccc", &head, ("dog", "Z"));
            let mut other = store.read_comments().unwrap().pop().unwrap();
            for i in 0..2_000 {
                other["id"] = json!(format!("cccc{i:04}"));
                store.append_comment(&other.to_string()).unwrap();
            }
            let (send, receive) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let applied = apply_suggestion(&store, "aaaaaaaa", false, AGENT).unwrap();
                send.send(applied.value.not_applicable)
            });
            let found = receive.recv_timeout(std::time::Duration::from_secs(30));
            assert_eq!(found.expect("it took too long"), ["bbbbbbbb"]);
            drop(dir);
        }
    }

    /// Deleting all of a line's words deletes the line.
    #[test]
    fn a_deleted_line_overlaps_what_was_left_of_it() {
        let text = "a\nb  \nc\n";
        let (_dir, store) = doc(text);
        suggest_at(&store, "aaaaaaaa", text, ("b", ""));
        suggest_at(&store, "bbbbbbbb", text, ("  ", " "));
        suggest_at(&store, "cccccccc", text, ("c", "d"));
        let applied = apply_suggestion(&store, "aaaaaaaa", false, AGENT).unwrap();
        assert_eq!(store_text(&store), "a\nc\n");
        assert_eq!(applied.value.not_applicable, ["bbbbbbbb"]);
    }

    /// Older versions made suggestions on blank lines, whose anchors are empty.
    #[test]
    fn a_suggestion_on_a_blank_line_overlaps_one_around_it() {
        let head = "a\n\nb\n\nc\n";
        for (applied, other) in [("aaaaaaaa", "bbbbbbbb"), ("bbbbbbbb", "aaaaaaaa")] {
            let (_dir, store) = doc(head);
            // The offsets in the file differ, but not the text around the blank line.
            store.overwrite_working_copy("a\r\n\r\nb\n\nc\n").unwrap();
            suggest_at(&store, "aaaaaaaa", head, ("b\n\nc", "X"));
            suggest_at(&store, "bbbbbbbb", head, ("b\n", "Y"));
            let mut blank = store.read_comments().unwrap().remove(1);
            blank["anchor"]["start"] = json!(5);
            blank["anchor"]["end"] = json!(5);
            blank["anchor"]["exact"] = json!("");
            blank["anchor"]["prefix"] = json!("b\n");
            blank["anchor"]["suffix"] = json!("\nc\n");
            store.append_comment(&blank.to_string()).unwrap();
            let done = apply_suggestion(&store, applied, false, AGENT).unwrap();
            assert_eq!(done.value.not_applicable, [other]);
        }
    }

    /// Canonicalizing the file removes the tab.
    #[test]
    fn a_suggestion_on_whitespace_that_is_not_committed_is_refused() {
        let (_dir, store) = doc("\n");
        store.overwrite_working_copy("\t\n").unwrap();
        suggest_at(&store, "aaaaaaaa", "\t\n", ("\t", "X"));
        let result = apply_suggestion(&store, "aaaaaaaa", false, AGENT);
        assert_fails(result, ErrorKind::StaleAnchor);
        assert_eq!(store.read_working_copy().unwrap(), "\t\n");
    }

    #[test]
    fn log_reports_history_it_cannot_read() {
        let (_dir, store) = doc("one\n");
        let head = store.read_head().unwrap().unwrap();
        let root = store.read_revision(&head).unwrap().parents.remove(0);
        fs::remove_file(store.verso_dir().join("objects").join(&root)).unwrap();

        let log = |limit| log(&store, limit).unwrap();
        let outcome = log(None);
        assert_eq!(outcome.notices[0].kind, NoticeKind::History);
        assert_eq!(outcome.value.remaining, 0);
        let entries = serde_json::to_value(&outcome.value.entries).unwrap();
        assert_eq!(entries[0]["revision"]["rev_id"], json!(head));
        assert_eq!(entries[0]["author"], "Ann <ann@example.com>");
        assert_eq!(entries[1]["state"], "unreadable");
        assert_eq!(entries[1]["rev_id"], json!(root));
        let first = log(Some(1)).value;
        assert_eq!((first.entries.len(), first.remaining), (1, 1));
    }

    #[test]
    fn status_survives_assets_it_cannot_check() {
        let (_dir, store) = doc("one\n");
        let mut config = store.read_config().unwrap();
        config.document.assets_dirs = Some(vec!["/elsewhere".to_string()]);
        store.write_config(&config).unwrap();
        let status = serde_json::to_value(status(&store).unwrap().value).unwrap();
        assert_eq!(status["modified"], false);
        assert_eq!(status["assets"], json!(null));
        let error = status["assets_error"].as_str().unwrap();
        assert!(error.contains("/elsewhere"), "{error}");
    }

    /// When the index says the document was last used.
    fn last_seen(store: &Store) -> Option<String> {
        let path = index::canonical_entry_path(&store.working_copy_path().to_string_lossy());
        let entries = index::read_index().unwrap();
        let entry = entries.into_iter().find(|e| e.path == path);
        entry.map(|e| e.last_seen)
    }

    /// Doing something to a document is how the daemon hears of it.
    #[test]
    fn writes_are_recorded_in_the_index() {
        let (_dir, store) = doc("one\n");
        let recorded = |op: &dyn Fn()| {
            let before = last_seen(&store);
            std::thread::sleep(std::time::Duration::from_millis(5));
            op();
            last_seen(&store) != before
        };
        let suggest = || {
            let created =
                create_suggestion(&store, &AnchorTarget::Line(1), "x", None, AGENT).unwrap();
            created.value.id
        };
        assert!(recorded(&|| drop(comment(&store, on_line(1)).unwrap())));
        assert!(!recorded(&|| drop(list_comments(&store, true).unwrap())));
        assert!(recorded(&|| drop(suggest())));
        assert!(!recorded(&|| drop(list_suggestions(&store, true).unwrap())));
        assert!(!recorded(&|| drop(log(&store, None).unwrap())));
        assert!(!recorded(&|| drop(
            comment(&store, on_line(9)).unwrap_err()
        )));

        let id = comment(&store, on_line(1)).unwrap().value.id;
        assert!(recorded(&|| drop(
            resolve_comment(&store, &id, AGENT).unwrap()
        )));
        let id = suggest();
        assert!(recorded(&|| drop(
            reject_suggestion(&store, &id, None, AGENT).unwrap()
        )));
        let id = suggest();
        assert!(recorded(&|| drop(
            apply_suggestion(&store, &id, false, AGENT).unwrap()
        )));
        assert!(recorded(&|| drop(commit(&store, None, AGENT).unwrap())));
        // Nothing to commit.
        assert!(!recorded(&|| drop(commit(&store, None, AGENT).unwrap())));

        // One that fails after changing the file or HEAD is recorded too.
        for and_commit in [false, true] {
            let (_dir, store) = doc("one\n");
            let id = create_suggestion(&store, &AnchorTarget::Line(1), "ONE", None, AGENT)
                .unwrap()
                .value
                .id;
            let before = last_seen(&store);
            std::thread::sleep(std::time::Duration::from_millis(5));
            let _edit = outside_edit::before_each_write(|store| {
                // Neither readable nor writable as a file.
                let comments = store.verso_dir().join("comments.jsonl");
                let _ = fs::remove_file(&comments);
                let _ = fs::create_dir(&comments);
            });
            let error = apply_suggestion(&store, &id, and_commit, AGENT).unwrap_err();
            assert_eq!(
                fs::read_to_string(store.working_copy_path()).unwrap(),
                "ONE\n"
            );
            assert_ne!(last_seen(&store), before);
            let head = store.read_head().unwrap().unwrap();
            let message = format!("{:#}", error.cause);
            let committed = message.starts_with(&format!("committed as {head}"));
            assert_eq!(committed, and_commit, "{message}");
        }
    }

    /// Unit tests in one process share a state directory, so this breaks that
    /// of a process of its own.
    #[cfg(unix)]
    #[test]
    fn an_index_without_write_ahead_logging_is_a_notice() {
        const CHILD: &str = "VERSO_TEST_INDEX_WITHOUT_WAL";
        let Some(child) = std::env::var_os(CHILD) else {
            // The first use of the index gives the notice.
            for first in ["write", "share URL"] {
                let name = "ops::tests::an_index_without_write_ahead_logging_is_a_notice";
                let out = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", name, "--nocapture"])
                    .env(CHILD, first)
                    .output()
                    .unwrap();
                let stdout = String::from_utf8_lossy(&out.stdout);
                assert!(
                    out.status.success() && stdout.contains("1 passed"),
                    "{out:?}"
                );
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(!stderr.contains("rollback journal"), "{stderr}");
            }
            return;
        };
        let (_dir, store) = doc("one\n");
        // SQLite doesn't follow a symlink to its shared memory file.
        let shm = crate::home::verso_home_dir().unwrap().join("state.db-shm");
        std::os::unix::fs::symlink("nowhere", shm).unwrap();
        let notices = if child == "write" {
            comment(&store, on_line(1)).unwrap().notices
        } else {
            let unknown = open_shared("https://verso.example/d/unknown");
            unknown.unwrap_err().notices
        };
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].kind, NoticeKind::Index);
        assert!(
            notices[0].message.contains("rollback journal"),
            "{notices:?}"
        );
        // The index is updated all the same, and works from now on.
        assert!(last_seen(&store).is_some());
        assert_eq!(comment(&store, on_line(1)).unwrap().notices, []);
    }

    #[test]
    fn a_lock_held_elsewhere_is_busy() {
        let (_dir, store) = doc("one\n");
        let _guard = store.lock().unwrap();
        // The lock is re-entrant on its own thread.
        std::thread::scope(|scope| {
            let wait = || {
                let timeout = std::time::Duration::from_millis(10);
                let result = run(|_| store.lock_with_timeout(timeout).map(drop));
                assert_fails(result, ErrorKind::Busy);
            };
            scope.spawn(wait).join().unwrap();
        });
    }

    #[test]
    fn asset_files_are_only_written_for_media() {
        let dir = tempfile::tempdir().unwrap();
        for path in [
            "a.png",
            "assets/a b.JpEg",
            "assets//sub/a.svg",
            "Acme Inc./a.v2.webm",
            "a\u{200d}b/é.opus",
            "a.jfif",
            "a.heif",
            "a.jxl",
            "a.weba",
            "a.mkv",
        ] {
            assert_eq!(why_not_written(dir.path(), path), None, "{path:?}");
        }
        for (path, why) in [
            ("a", "end like"),
            ("png", "end like"),
            ("a.png/b", "end like"),
            ("a.png.", "end like"),
            ("a.png ", "end like"),
            ("a.png\u{200b}", "end like"),
            ("a.\u{17f}vg", "end like"),
            ("tasks.json", "end like"),
            (".png", "hidden"),
            (".a/b.png", "hidden"),
            ("a/.b.png", "hidden"),
            (".//a.png", "hidden"),
            ("\u{200c}\u{feff}.a/b.png", "hidden"),
            (" .a/b.png", "hidden"),
            ("a\0.png", "control"),
            ("a\\b.png", "backslash"),
            (".Verso.x/a.png", "own files"),
            (".ver\u{17f}o.x/a.png", "own files"),
        ] {
            let found = why_not_written(dir.path(), path);
            assert!(
                found.is_some_and(|w| w.contains(why)),
                "{path:?}: {found:?}"
            );
        }
    }

    /// Each revision is read once, however many files are looked up.
    #[test]
    fn history_is_walked_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(dir.path(), "doc").unwrap();
        let mut head: Option<String> = None;
        for i in 0..3 {
            let entry = |name: &str| objects::AssetEntry {
                path: format!("assets/{name}.pdf"),
                hash: objects::compute_asset_hash(format!("{name}{i}").as_bytes()).0,
                size: 2,
            };
            let mut rev = Revision {
                rev_id: String::new(),
                parents: head.into_iter().collect(),
                contributor: "someone".to_string(),
                message: None,
                content_hash: canon::content_hash(""),
                assets: vec![entry("a"), entry("b")],
                created_at: "2026-01-01T00:00:00.000Z".to_string(),
                session: None,
            };
            rev.rev_id = Revision::compute_id(
                &rev.parents,
                &rev.contributor,
                None,
                &rev.content_hash,
                &rev.assets,
            );
            store.store_revision(&rev).unwrap();
            head = Some(rev.rev_id);
        }
        store.write_head(&head.unwrap()).unwrap();
        let mut history = History::new(&store).unwrap();
        let hash = |data: &str| objects::compute_asset_hash(data.as_bytes()).0;
        assert!(!history.is_left_behind("assets/a.pdf", &hash("mine")));
        fs::remove_dir_all(store.verso_dir().join("objects")).unwrap();
        assert!(history.is_left_behind("assets/a.pdf", &hash("a0")));
        assert!(history.is_left_behind("assets/b.pdf", &hash("b1")));
        assert!(!history.is_left_behind("assets/b.pdf", &hash("a1")));
    }
}
