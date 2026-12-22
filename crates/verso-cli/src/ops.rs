//! What the read, comment, suggest, commit, status and log commands do, as functions
//! that return data. Nothing here prints or exits: results, and anything the
//! user should be told along the way ([`Notice`]), go back to the caller. That
//! lets callers without a terminal use them, such as an MCP server, whose
//! stdout carries its protocol.
//!
//! The exception is in verso-core: re-anchoring still warns about a malformed
//! anchor on stderr.
//!
//! Open a document with [`open`]. Each operation (a function returning
//! [`OpResult`]) takes the store lock itself; callers of the other functions
//! that write must hold it.

use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

use crate::index;
use crate::time::now_iso8601;
use verso_core::annotations::to_storage_json;
use verso_core::blocks::{self, Block};
use verso_core::canon;
use verso_core::objects::{
    self, compute_agent_contributor_id, compute_contributor_id, compute_suggestion_id, Anchor,
    Comment, Contributor, Revision, Suggestion,
};
use verso_core::reanchor;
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
    /// The global document index could not be updated, or its database can't
    /// work as it should here.
    Index,
    /// Part of the history could not be read.
    History,
    /// An asset is missing, or isn't tracked.
    Asset,
    /// Anchors became stale or orphaned.
    Anchor,
    /// The text read has uncommitted changes.
    Uncommitted,
}

impl Notice {
    fn new(kind: NoticeKind, message: impl Into<String>) -> Self {
        let message = message.into();
        Notice { kind, message }
    }
}

/// Why an operation failed.
#[derive(Debug)]
pub(crate) struct Error {
    /// The CLI only shows the message; `verso mcp` will use this.
    #[allow(dead_code)]
    pub(crate) kind: ErrorKind,
    /// Notices from before the failure. Still to be shown: what they report
    /// has happened.
    pub(crate) notices: Vec<Notice>,
    /// The message and its causes.
    pub(crate) cause: anyhow::Error,
}

/// The failures a caller may want to handle differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ErrorKind {
    /// The path isn't a verso document.
    NotADocument,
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
}

impl Failure {
    fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        let message = message.into();
        Failure { kind, message }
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
            let kind = match cause.downcast_ref::<Failure>() {
                Some(failure) => failure.kind,
                None if cause.is::<WorkingCopyChanged>() => ErrorKind::WorkingCopyChanged,
                None if is_timeout(&cause) => ErrorKind::Busy,
                None => ErrorKind::Other,
            };
            Err(Error {
                kind,
                notices,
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

// ---------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------

/// Open the document whose working copy is `file`.
pub(crate) fn open(file: &Path) -> std::result::Result<Store, Error> {
    Store::open_for_file(file).map_err(|cause| Error {
        kind: ErrorKind::NotADocument,
        notices: Vec::new(),
        cause,
    })
}

/// How well an anchor is known to match the text at `HEAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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

fn is_type(obj: &serde_json::Value, obj_type: &str) -> bool {
    obj.get("type").and_then(|v| v.as_str()) == Some(obj_type)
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
    /// Whether the text differs from `head`.
    pub(crate) modified: bool,
    pub(crate) active_comments: usize,
    pub(crate) resolved_comments: usize,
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
        let modified = head_rev.content_hash != canon::content_hash(&canonical);

        let comments = store.read_comments()?;
        let count = |obj_type: &str, status: &str| {
            let counted = |obj: &&serde_json::Value| {
                is_type(obj, obj_type) && obj.get("status").and_then(|v| v.as_str()) == Some(status)
            };
            comments.iter().filter(counted).count()
        };

        // A broken asset setup shouldn't hide the rest.
        let (assets, assets_error) = match asset_status(store, &canonical, &head_rev.assets) {
            Ok(assets) => (Some(assets), None),
            Err(e) => (None, Some(e)),
        };

        Ok(Status {
            head,
            author: format_contributor_display(store, &head_rev.contributor),
            modified,
            active_comments: count("comment", "active"),
            resolved_comments: count("comment", "resolved"),
            pending_suggestions: count("suggestion", "pending"),
            accepted_suggestions: count("suggestion", "accepted"),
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

/// `HEAD` and its ancestors, breadth first, at most `limit` of them.
pub(crate) fn log(store: &Store, limit: Option<usize>) -> OpResult<Vec<LogEntry>> {
    run(|notices| {
        let _guard = store.read_lock()?;
        let head = store.read_head()?.context("no HEAD revision")?;
        let contributors = store.read_contributors().unwrap_or_default();

        let mut queue = std::collections::VecDeque::new();
        let mut visited = std::collections::HashSet::new();
        let mut entries: Vec<LogEntry> = Vec::new();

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
                    let author =
                        contributor_display(&contributors, &revision.contributor, None, None);
                    entries.push(LogEntry::Readable { revision, author });
                }
                Err(e) => {
                    let message =
                        format!("{e:#}\n  (ancestor history beyond this revision is not shown)");
                    notices.push(Notice::new(NoticeKind::History, message));
                    entries.push(LogEntry::Unreadable {
                        rev_id,
                        error: format!("{}", e),
                    });
                }
            }
        }

        entries.truncate(limit.unwrap_or(usize::MAX));
        Ok(entries)
    })
}

/// The active comments, or with `all` the resolved and deleted ones too.
pub(crate) fn list_comments(store: &Store, all: bool) -> OpResult<Vec<CommentInfo>> {
    run(|_| {
        let _guard = store.read_lock()?;
        let comments = store.read_comments()?;
        let contributors = store.read_contributors().unwrap_or_default();
        Ok(comments
            .iter()
            .filter(|obj| is_type(obj, "comment"))
            .map(|obj| CommentInfo::read(obj, &contributors))
            .filter(|comment| all || comment.status == "active")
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

        let (contributor_id, contributor_name, contributor_email) = match new.author {
            Some(author) => {
                let (name, email) = parse_author_string(author)?;
                let agent = agent.name()?;
                let cid = match agent.as_deref() {
                    Some(agent) => compute_agent_contributor_id(&email, agent),
                    None => compute_contributor_id(&email),
                };
                register_contributor(store, &cid, &name, &email, agent)?;
                (cid, name, email)
            }
            None => ensure_contributor(store, agent, notices)?,
        };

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

        let anchor = match new.target {
            Some(AnchorTarget::Line(l)) => Some(build_anchor(store, l)?),
            Some(AnchorTarget::Quote { text, occurrence }) => {
                Some(build_quote_anchor(store, &text, occurrence)?)
            }
            None => None,
        };

        // Read comments once for `reply_to` and the collision check below
        let existing = store.read_comments()?;

        // For a reply, find the parent comment and derive thread_id and
        // parent_comment_id. For top-level comments, thread_id = own id.
        let (parent_comment_id, thread_id_for_reply) = if let Some(reply_to) = new.reply_to {
            let parent = resolve_comment_by_id(&existing, reply_to)?;
            let parent_id = text(parent, "id").context("parent comment has no id")?;
            // Inherit thread root; fall back to parent's own id for pre-thread_id comments
            let thread = text(parent, "thread_id").unwrap_or_else(|| parent_id.clone());
            (Some(parent_id), Some(thread))
        } else {
            (None, None)
        };

        let id = objects::compute_comment_id(
            &contributor_id,
            &created_at,
            new.body,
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
            body: new.body.to_string(),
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

/// Resolve the comment with this ID or unique prefix.
pub(crate) fn resolve_comment(
    store: &Store,
    comment_id: &str,
    agent: Agent,
) -> OpResult<CommentInfo> {
    run_write(store, |notices, changed| {
        let comments = store.read_comments()?;

        let matched = resolve_comment_by_id(&comments, comment_id)?;
        let mut comment: Comment =
            serde_json::from_value(matched.clone()).context("failed to deserialize comment")?;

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

        let (resolver, _, _) = ensure_contributor(store, agent, notices)?;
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

/// Suggest replacing line `line` (1-based) of `HEAD`'s text with `replacement`,
/// or deleting it if that is empty.
pub(crate) fn create_suggestion(
    store: &Store,
    line: usize,
    replacement: &str,
    agent: Agent,
) -> OpResult<SuggestionInfo> {
    run_write(store, |notices, changed| {
        if line == 0 {
            fail!(InvalidInput, "line number must be 1 or greater");
        }

        let head = store
            .read_head()?
            .context("no HEAD revision (run `verso new`)")?;
        let head_rev = store.read_revision(&head)?;
        let content = String::from_utf8(store.read_object(&head_rev.content_hash)?)?;

        let lines: Vec<&str> = content.lines().collect();
        if line > lines.len() {
            fail!(
                InvalidInput,
                "line {} is out of range (document has {} lines)",
                line,
                lines.len()
            );
        }

        let target_line = lines[line - 1];

        // A blank line would give a zero-length anchor (exact = "", end == start),
        // which spec §4.2 forbids: the browser has nothing to mark and `verso
        // serve` can't locate it to accept.
        if target_line.is_empty() {
            fail!(
                InvalidInput,
                "line {} is blank; suggest a change to a neighboring line instead",
                line
            );
        }

        // A fence line renders as nothing: the browser has no text to mark, and
        // deleting or rewriting it changes where the code block ends.
        if fence_delimiter_lines(&content).contains(&(line - 1)) {
            fail!(InvalidInput,
                "line {} is a code fence delimiter; suggest changes to the code inside the block instead",
                line
            );
        }

        // NFC-normalize replacement text per spec Section 3.7
        let replacement_nfc: String = replacement.nfc().collect();

        // Compute USV offsets for each line
        let mut line_starts: Vec<usize> = Vec::with_capacity(lines.len());
        let mut offset = 0usize;
        for l in &lines {
            line_starts.push(offset);
            offset += l.chars().count() + 1; // +1 for newline
        }

        let start = line_starts[line - 1];
        let end = start + target_line.chars().count();

        // Build prefix and suffix (up to 64 USVs) constrained to the same block.
        // Block boundaries are approximated by blank lines per spec Section 13.2.
        let all_chars: Vec<char> = content.chars().collect();

        // Find block start: position after the nearest preceding blank line
        let mut block_start = 0usize;
        for i in 0..(line - 1) {
            if lines[i].trim().is_empty() {
                if i + 1 < line_starts.len() {
                    block_start = line_starts[i + 1];
                } else {
                    block_start = offset;
                }
            }
        }

        // Find block end: position at the first following blank line
        let mut block_end = all_chars.len();
        for i in line..lines.len() {
            if lines[i].trim().is_empty() {
                block_end = line_starts[i];
                break;
            }
        }

        // Build prefix (up to 64 USVs before start, within block)
        let prefix_start = start.saturating_sub(64).max(block_start);
        let prefix: String = all_chars[prefix_start..start].iter().collect();

        // Build suffix (up to 64 USVs after end, within block)
        let suffix_end = (end + 64).min(all_chars.len()).min(block_end);
        let suffix: String = all_chars[end..suffix_end].iter().collect();

        let anchor = Anchor {
            rev: head,
            start,
            end,
            exact: target_line.to_string(),
            prefix,
            suffix,
        };

        let (contributor_id, contributor_name, contributor_email) =
            ensure_contributor(store, agent, notices)?;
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

fn suggestion_info(store: &Store, obj: &serde_json::Value) -> SuggestionInfo {
    SuggestionInfo::read(obj, &store.read_contributors().unwrap_or_default())
}

/// What applying a suggestion did.
#[derive(Debug, Serialize)]
pub(crate) struct AppliedSuggestion {
    pub(crate) suggestion: SuggestionInfo,
    /// The commit, if one was asked for.
    pub(crate) commit: Option<Commit>,
    /// IDs of the pending suggestions that overlapped it, now `not_applicable`.
    pub(crate) not_applicable: Vec<String>,
}

/// Apply the suggestion with this ID prefix to the working copy, and commit
/// the working copy if `and_commit`.
pub(crate) fn apply_suggestion(
    store: &Store,
    suggestion_id: &str,
    and_commit: bool,
    agent: Agent,
) -> OpResult<AppliedSuggestion> {
    run_write(store, |notices, changed| {
        if and_commit {
            // Fail on a malformed agent name before touching the working copy.
            agent.name()?;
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
        // has changed, and an ORPHANED one's can't be located, so the replacement
        // would land on a different span than it was written for. Re-anchoring moves
        // pending suggestions to the new rev even when only fuzzy-matched, so the rev
        // check below doesn't catch these.
        match AnchorState::stored(&obj) {
            AnchorState::Stale => fail!(StaleAnchor,
                "cannot apply suggestion {}: its anchor is stale (the text it replaces has changed since it was made)",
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
        let exact = anchor.get("exact").and_then(|v| v.as_str()).unwrap_or("");

        let working = store.read_working_copy()?;
        let mut content = working.clone();

        // Find and apply the replacement
        if !exact.is_empty() {
            let exact_matches: Vec<_> = content.match_indices(exact).collect();
            let found_range = match exact_matches.len() {
                1 => {
                    let (pos, _) = exact_matches[0];
                    Some(pos..pos + exact.len())
                }
                0 => {
                    // Fall back to whitespace-insensitive matching: the anchor may
                    // have been authored against rendered (unwrapped) text while
                    // the working copy hard-wraps the same phrase across lines.
                    let ws_matches = reanchor::find_ws_insensitive_matches(&content, exact);
                    match ws_matches.len() {
                        0 => None,
                        1 => Some(ws_matches[0].clone()),
                        n => fail!(Ambiguous,
                            "cannot apply suggestion {}: anchored text \"{}\" is ambiguous ({} occurrences)",
                            id, exact, n
                        ),
                    }
                }
                n => {
                    fail!(Ambiguous,
                    "cannot apply suggestion {}: anchored text \"{}\" is ambiguous ({} occurrences)",
                    id, exact, n
                )
                }
            };

            match found_range {
                None => {
                    fail!(NoMatch,
                    "cannot apply suggestion {}: anchored text \"{}\" not found in working copy",
                    id,
                    exact
                )
                }
                Some(range) => {
                    // A deletion that empties its line removes the line too.
                    let (start, end) = verso_core::edit::accept_span(
                        &content,
                        range.start,
                        range.end,
                        replacement,
                    );
                    content.replace_range(start..end, replacement);
                }
            }
        } else {
            // Empty exact: use prefix/suffix to locate the insertion point
            let prefix = anchor.get("prefix").and_then(|v| v.as_str()).unwrap_or("");
            let suffix = anchor.get("suffix").and_then(|v| v.as_str()).unwrap_or("");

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
                }
                n => fail!(Ambiguous,
                    "cannot apply suggestion {}: empty anchored range is ambiguous ({} candidate positions)",
                    id, n
                ),
            }
        }

        // Before anything is written, as it fails when no author is configured.
        let (accepter, _, _) = ensure_contributor(store, agent, notices)?;

        // Write the modified working copy first
        replace_working_copy(store, Some(&working), &content)?;
        *changed = true;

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

        let commit = if and_commit {
            let message = format!("Apply suggestion {}", id);
            let commit = commit_locked(store, Some(&message), agent, notices, changed)?;
            updated["applied_in_rev"] = serde_json::Value::String(commit.rev_id.clone());
            Some(commit)
        } else {
            None
        };

        let json = serde_json::to_string(&updated)?;
        store.append_comment(&json).map_err(|e| match &commit {
            // Applying it again would be wrong, so say how far this got.
            Some(commit) => e.context(format!(
                "committed as {}, but could not mark suggestion {} accepted",
                commit.rev_id, id
            )),
            None => e,
        })?;

        let mut not_applicable = Vec::new();
        // Mark overlapping pending suggestions as not_applicable (spec Section 16.2)
        let anchor_start = anchor.get("start").and_then(|v| v.as_u64());
        let anchor_end = anchor.get("end").and_then(|v| v.as_u64());
        if let (Some(applied_start), Some(applied_end)) = (anchor_start, anchor_end) {
            for other in &all_comments {
                if other.get("type").and_then(|v| v.as_str()) != Some("suggestion") {
                    continue;
                }
                let other_id = other.get("id").and_then(|v| v.as_str()).unwrap_or("");
                if other_id == id {
                    continue;
                }
                if other.get("status").and_then(|v| v.as_str()) != Some("pending") {
                    continue;
                }
                if let Some(other_anchor) = other.get("anchor") {
                    // Offsets are only comparable within one revision. The applied
                    // anchor names HEAD (checked above); a STALE or ORPHANED anchor
                    // keeps its old revision's offsets, so its current location is
                    // unknown. Leave it pending rather than guess.
                    if other_anchor.get("rev") != anchor.get("rev") {
                        continue;
                    }
                    let other_start = other_anchor
                        .get("start")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let other_end = other_anchor
                        .get("end")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    // Check for overlap: ranges overlap if start < other_end && other_start < end
                    if applied_start < other_end && other_start < applied_end {
                        let mut invalidated = other.clone();
                        invalidated["status"] =
                            serde_json::Value::String("not_applicable".to_string());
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
                }
            }
        }

        Ok(AppliedSuggestion {
            suggestion: suggestion_info(store, &updated),
            commit,
            not_applicable,
        })
    })
}

/// Reject the suggestion with this ID prefix.
pub(crate) fn reject_suggestion(
    store: &Store,
    suggestion_id: &str,
    reason: Option<&str>,
    agent: Agent,
) -> OpResult<SuggestionInfo> {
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

        let (rejecter, _, _) = ensure_contributor(store, agent, notices)?;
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

/// What a commit did.
#[derive(Debug, Serialize)]
pub(crate) struct Commit {
    /// False if there was nothing to commit.
    pub(crate) committed: bool,
    /// `HEAD` afterwards: the new revision, if `committed`.
    pub(crate) rev_id: String,
    pub(crate) message: Option<String>,
    /// Another program changed or deleted the file during the commit. That
    /// change was kept, uncommitted; the revision holds the text from before it.
    pub(crate) changed_meanwhile: bool,
}

/// Commit the working copy.
pub(crate) fn commit(store: &Store, message: Option<&str>, agent: Agent) -> OpResult<Commit> {
    run_write(store, |notices, changed| {
        commit_locked(store, message, agent, notices, changed)
    })
}

/// [`commit`], within [`run_write`].
fn commit_locked(
    store: &Store,
    message: Option<&str>,
    agent: Agent,
    notices: &mut Vec<Notice>,
    changed: &mut bool,
) -> Result<Commit> {
    let content = store.read_working_copy()?;
    let canonical = canon::canonicalize(&content);
    let content_hash = canon::content_hash(&canonical);

    let head = store
        .read_head()?
        .context("no HEAD revision (run `verso new`)")?;
    let head_rev = store.read_revision(&head)?;

    let (pending_assets, asset_warnings) =
        collect_commit_assets(store, &canonical, &head_rev.assets)?;
    let assets: Vec<objects::AssetEntry> = pending_assets.iter().map(|p| p.entry.clone()).collect();
    notices.extend(
        asset_warnings
            .into_iter()
            .map(|w| Notice::new(NoticeKind::Asset, w)),
    );

    if head_rev.content_hash == content_hash && head_rev.assets == assets {
        return Ok(Commit {
            committed: false,
            rev_id: head,
            message: head_rev.message,
            changed_meanwhile: false,
        });
    }

    write_commit_asset_blobs(store, &pending_assets)?;

    let (contributor_id, _, _) = ensure_contributor(store, agent, notices)?;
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
        parents: vec![head],
        contributor: contributor_id,
        message: message.map(|s| s.to_string()),
        content_hash,
        assets,
        created_at: now_iso8601(),
        session: None,
    };

    store.store_revision(&rev)?;
    let undisturbed = canonicalize_working_copy(store, &content, &canonical)?;
    *changed = true;
    store.write_head(&rev_id)?;

    // Re-anchor comments and suggestions to the new revision
    reanchor(store, &canonical, &rev_id, notices).with_context(|| {
        format!("committed as {rev_id}, but could not re-anchor comments and suggestions")
    })?;

    Ok(Commit {
        committed: true,
        rev_id,
        message: rev.message,
        changed_meanwhile: !undisturbed,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthorSource {
    /// `[author]` in the document's `config.toml`.
    Config,
    /// `VERSO_AUTHOR_NAME` / `VERSO_AUTHOR_EMAIL`.
    Env,
    /// `[author]` in the user config (`~/.verso/config.toml`).
    UserConfig,
    /// `git config user.name` / `user.email`.
    Git,
}

/// Resolve author name and email from config, env vars, or git config.
/// Returns (name, email, source).
fn resolve_author_identity(store: &Store) -> Result<(String, String, AuthorSource)> {
    let config = store.read_config()?;
    if let Some(a) = &config.author {
        return Ok((a.name.clone(), a.email.clone(), AuthorSource::Config));
    }

    // Check env vars
    let env_name = std::env::var("VERSO_AUTHOR_NAME").ok();
    let env_email = std::env::var("VERSO_AUTHOR_EMAIL").ok();
    if let (Some(name), Some(email)) = (env_name, env_email) {
        return Ok((name, email, AuthorSource::Env));
    }

    if let Some(a) = crate::cli::load_user_config()?.author {
        let name = a.name.as_deref().unwrap_or("").trim();
        let email = a.email.as_deref().unwrap_or("").trim();
        if !name.is_empty() && !email.is_empty() {
            return Ok((
                name.to_string(),
                email.to_string(),
                AuthorSource::UserConfig,
            ));
        }
    }

    // Try git config fallback
    if let (Ok(name_out), Ok(email_out)) = (
        std::process::Command::new("git")
            .args(["config", "--get", "user.name"])
            .output(),
        std::process::Command::new("git")
            .args(["config", "--get", "user.email"])
            .output(),
    ) {
        let name = String::from_utf8_lossy(&name_out.stdout).trim().to_string();
        let email = String::from_utf8_lossy(&email_out.stdout)
            .trim()
            .to_string();
        if !name.is_empty() && !email.is_empty() {
            return Ok((name, email, AuthorSource::Git));
        }
    }

    fail!(NoAuthor, "author identity not configured (set [author] in this document's Verso config, set VERSO_AUTHOR_NAME and VERSO_AUTHOR_EMAIL, set [author] in ~/.verso/config.toml, or configure git user.name and user.email)")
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
fn parse_author_string(author: &str) -> Result<(String, String)> {
    let author = author.trim();
    if let Some(lt) = author.find('<') {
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
    let config = store.read_config()?;

    let (name, email, source) = if let Some(ref a) = config.author {
        (a.name.clone(), a.email.clone(), AuthorSource::Config)
    } else {
        resolve_author_identity(store)?
    };

    let cid = config
        .author
        .as_ref()
        .and_then(|a| a.contributor_id.clone())
        .unwrap_or_else(|| compute_contributor_id(&email));

    // Persist contributor_id to config if not already set
    if config.author.is_none()
        || config
            .author
            .as_ref()
            .and_then(|a| a.contributor_id.as_ref())
            .is_none()
    {
        let mut config = config;
        config.author = Some(verso_core::store::AuthorConfig {
            name: name.clone(),
            email: email.clone(),
            contributor_id: Some(cid.clone()),
        });
        store.write_config(&config)?;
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
    }

    let cid = match agent.as_deref() {
        Some(agent) => compute_agent_contributor_id(&email, agent),
        None => cid,
    };
    register_contributor(store, &cid, &name, &email, agent)?;
    Ok((cid, name, email))
}

/// Add a contributor to `contributors.jsonl`, or update its record if the
/// name or email changed. An agent keeps the spelling it was first recorded
/// with (`Claude` and `claude` share an ID), unless that is malformed.
fn register_contributor(
    store: &Store,
    id: &str,
    name: &str,
    email: &str,
    agent: Option<String>,
) -> Result<()> {
    let contributors = store.read_contributors()?;
    let known = contributors.iter().find(|c| c.id == id);
    let new = Contributor {
        id: id.to_string(),
        name: name.to_string(),
        email: email.to_string(),
        agent,
    };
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
    Ok(())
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
/// exist, isn't a file, or fails either check.
pub(crate) fn resolve_asset_file(store: &Store, path: &str) -> Option<PathBuf> {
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
    if !canonical_file.starts_with(&canonical_dir) {
        return None;
    }
    Some(canonical_file)
}

/// Resolve configured `assets_dirs` as paths relative to `store.root`,
/// suitable for building asset-reference regexes. Errors if a configured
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
/// its file is currently missing). Blob writes are deferred until after the
/// caller confirms the commit isn't a no-op, so a `verso commit` that
/// changes nothing does no disk writes.
pub(crate) struct PendingAsset {
    pub(crate) entry: objects::AssetEntry,
    data: Option<Vec<u8>>,
}

/// The directory portion of a recorded asset path (everything before the
/// final `/`), used to keep scanning that specific location even if
/// `assets_dirs` no longer configures it.
fn asset_dir_prefix(path: &str) -> Option<&str> {
    path.rfind('/').map(|idx| &path[..idx])
}

/// The directories a commit scans for asset references: the configured
/// `assets_dirs`, plus the directory each `head_assets` entry already lives
/// in (see [`collect_commit_assets`] for why).
pub(crate) fn tracked_asset_dirs(
    store: &Store,
    head_assets: &[objects::AssetEntry],
) -> Result<Vec<String>> {
    let mut dirs = assets_dirs_relative(store)?;
    for entry in head_assets {
        if let Some(prefix) = asset_dir_prefix(&entry.path) {
            if !dirs.iter().any(|d| d == prefix) {
                dirs.push(prefix.to_string());
            }
        }
    }
    Ok(dirs)
}

/// Scan `canonical` for asset references and hash each one that exists on
/// disk, returning the new revision's sorted asset list paired with the
/// bytes to write as blobs (call `write_commit_asset_blobs` once the commit
/// is confirmed to proceed), plus any warnings to show the user. Per §23.3 a
/// missing asset SHOULD warn but MUST NOT fail the commit; entries carried
/// over from `head_assets` for still-missing paths are kept.
///
/// Scans the union of the currently configured `assets_dirs` and the
/// directory each `head_assets` entry already lives in — not just the
/// current config. Scanning only the current config would silently drop a
/// still-referenced HEAD asset the moment its directory is narrowed out of
/// `assets_dirs`, producing a revision that no longer records a file the
/// Markdown still visibly references (the same silent loss that
/// recording assets prevents, reached through a config edit instead of a code path).
/// Limiting the reinstated scope to each tracked path's own directory —
/// rather than reinstating `assets_dirs` wholesale — still lets narrowing
/// stop new, never-tracked files under a dropped directory from being
/// picked up; only directories that already contain a tracked asset keep
/// being scanned.
pub(crate) fn collect_commit_assets(
    store: &Store,
    canonical: &str,
    head_assets: &[objects::AssetEntry],
) -> Result<(Vec<PendingAsset>, Vec<String>)> {
    let dirs = tracked_asset_dirs(store, head_assets)?;

    let refs = objects::scan_asset_references(canonical, &dirs);
    let head_by_path: std::collections::HashMap<&str, &objects::AssetEntry> =
        head_assets.iter().map(|a| (a.path.as_str(), a)).collect();

    let mut assets = Vec::new();
    let mut warnings = Vec::new();
    for path in &refs {
        if objects::validate_asset_path(path).is_err() {
            warnings.push(format!("skipping invalid asset path: {}", path));
            continue;
        }
        match resolve_asset_file(store, path) {
            Some(full_path) => {
                let data = fs::read(&full_path)
                    .with_context(|| format!("failed to read asset: {}", path))?;
                let (hash, size) = objects::compute_asset_hash(&data);
                assets.push(PendingAsset {
                    entry: objects::AssetEntry {
                        path: path.clone(),
                        hash,
                        size,
                    },
                    data: Some(data),
                });
            }
            None => {
                warnings.push(format!("referenced asset not found on disk: {}", path));
                if let Some(entry) = head_by_path.get(path.as_str()) {
                    assets.push(PendingAsset {
                        entry: (*entry).clone(),
                        data: None,
                    });
                }
            }
        }
    }

    // Built from `refs` directly, before the per-path validate_asset_path/
    // resolve_asset_file checks above: a path that matched a configured
    // dir but turned out invalid or missing-on-disk already got its own
    // warning (or silent skip) in the loop above, so membership here is
    // enough to exclude it from the untracked-image scan below without
    // re-running those checks.
    let tracked: std::collections::BTreeSet<&str> = refs.iter().map(|s| s.as_str()).collect();
    for path in objects::scan_relative_image_references(canonical) {
        if tracked.contains(path.as_str()) {
            continue;
        }
        // A path with no directory component (an image next to the document
        // itself) has no assets_dirs entry to suggest, so it is out of
        // scope for this warning rather than silently dropped for another
        // reason — see spec §23.3.
        let Some(dir) = asset_dir_prefix(&path) else {
            continue;
        };
        // A nonexistent file gets the missing-asset warning above instead
        // (only for tracked paths); an untracked, nonexistent file gets
        // neither, since "not in a tracked directory" is the wrong
        // complaint for a broken reference.
        if resolve_asset_file(store, &path).is_none() {
            continue;
        }
        warnings.push(format!(
            "image '{}' is not in a tracked assets directory\n  add \"{}\" to [document] assets_dirs to track it",
            path, dir
        ));
    }

    assets.sort_by(|a, b| a.entry.path.cmp(&b.entry.path));
    Ok((assets, warnings))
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
    let dirs = assets_dirs_relative(store)?;

    // "New" and "missing" candidates not yet in HEAD's list are scoped to
    // the *currently* configured assets_dirs, per §23.1: config only governs
    // scanning for references a revision hasn't recorded yet. Once a path is
    // in HEAD's own asset list, its de-referenced/modified status must be
    // checked independently of config — via a literal search for that exact
    // recorded path — so a HEAD entry isn't wrongly reported de-referenced
    // just because `assets_dirs` changed after it was committed.
    let valid_refs: Vec<String> = objects::scan_asset_references(canonical, &dirs)
        .into_iter()
        .filter(|p| objects::validate_asset_path(p).is_ok())
        .collect();
    let head_by_path: std::collections::HashMap<&str, &objects::AssetEntry> =
        head_assets.iter().map(|a| (a.path.as_str(), a)).collect();

    let mut status = AssetStatus::default();

    // HEAD's own entries: de-referenced and modified are independent checks,
    // so a path that is both no longer referenced *and* changed on disk is
    // reported in both categories.
    for entry in head_assets {
        if !objects::is_asset_referenced(canonical, &entry.path) {
            status.dereferenced.push(entry.path.clone());
        }
        match resolve_asset_file(store, &entry.path) {
            Some(full_path) => {
                let data = fs::read(&full_path)
                    .with_context(|| format!("failed to read asset: {}", entry.path))?;
                let (hash, _) = objects::compute_asset_hash(&data);
                if hash != entry.hash {
                    status.modified.push(entry.path.clone());
                }
            }
            None => {
                // "missing" requires still being referenced (§23.7); an
                // absent asset that's no longer referenced is simply
                // de-referenced, already recorded above.
                if objects::is_asset_referenced(canonical, &entry.path) {
                    status.missing.push(entry.path.clone());
                }
            }
        }
    }

    // Candidates not yet in HEAD's list: new (on disk) or missing (not).
    for path in &valid_refs {
        if head_by_path.contains_key(path.as_str()) {
            continue;
        }
        if resolve_asset_file(store, path).is_some() {
            status.new.push(path.clone());
        } else {
            status.missing.push(path.clone());
        }
    }

    status.new.sort();
    status.modified.sort();
    status.dereferenced.sort();
    status.missing.sort();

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

/// Whether `e` says another program changed the working copy meanwhile.
pub(crate) fn is_working_copy_changed(e: &anyhow::Error) -> bool {
    e.is::<verso_core::store::WorkingCopyChanged>()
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

/// Re-anchor all active comments and pending suggestions to a new revision.
pub(crate) fn reanchor(
    store: &Store,
    content: &str,
    rev_id: &str,
    notices: &mut Vec<Notice>,
) -> Result<()> {
    let comments = store.read_comments()?;
    let updates = reanchor::reanchor_all_comments(&comments, content, rev_id);

    let mut stale_count = 0;
    let mut orphaned_count = 0;

    for (updated_obj, state) in &updates {
        match state {
            reanchor::AnchorState::Stale => stale_count += 1,
            reanchor::AnchorState::Orphaned => orphaned_count += 1,
            _ => {}
        }
        store.append_comment(&to_storage_json(updated_obj))?;
    }

    if stale_count > 0 {
        let message =
            format!("{stale_count} anchor(s) are STALE (text changed, review recommended)");
        notices.push(Notice::new(NoticeKind::Anchor, message));
    }
    if orphaned_count > 0 {
        let message =
            format!("{orphaned_count} anchor(s) are ORPHANED (text removed or unrecoverable)");
        notices.push(Notice::new(NoticeKind::Anchor, message));
    }
    Ok(())
}

/// Where `verso comment add` anchors a comment.
pub(crate) enum AnchorTarget {
    /// A whole line (1-based), from `--line`.
    Line(usize),
    /// The span exactly matching `text`, from `--quote`. `occurrence`
    /// (1-based, from `--occurrence`) picks one when the text occurs more
    /// than once; without it the text must be unique.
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

/// Build an anchor for the USV range `start..end` of `content`.
///
/// A block is a run of contiguous non-blank lines (an approximation of the
/// CommonMark blocks in spec §13.2: unlike the UI, a heading or list item not
/// separated by a blank line shares a block with its neighbours). `prefix`
/// takes up to 64 USVs of context clamped to the block holding the first USV
/// of the span, and `suffix` up to 64 USVs clamped to the block holding the
/// last one. The span itself may cross block boundaries (like
/// cross-block UI selections), but must start and end inside non-blank lines.
fn anchor_for_span(rev: String, content: &str, start: usize, end: usize) -> Result<Anchor> {
    let lines: Vec<&str> = content.lines().collect();
    if start >= end {
        bail!("anchor span is empty");
    }

    // USV offset at which each line begins (each line is followed by one LF)
    let mut line_starts = Vec::with_capacity(lines.len());
    let mut offset = 0usize;
    for l in &lines {
        line_starts.push(offset);
        offset += l.chars().count() + 1;
    }

    // Line holding USV `pos` (a line's terminating LF belongs to that line)
    let line_of = |pos: usize| -> Result<usize> {
        let idx = line_starts
            .partition_point(|&s| s <= pos)
            .checked_sub(1)
            .context("span is outside the document")?;
        if pos > line_starts[idx] + lines[idx].chars().count() {
            bail!("span is outside the document");
        }
        Ok(idx)
    };
    let first_line = line_of(start)?;
    let last_line = line_of(end - 1)?;
    if lines[first_line].trim().is_empty() || lines[last_line].trim().is_empty() {
        fail!(
            InvalidInput,
            "anchor must start and end inside a non-blank line"
        );
    }

    // Block (paragraph) boundaries around a non-blank line
    let block_start_offset = |idx: usize| -> usize {
        let first = (0..idx)
            .rev()
            .find(|&i| lines[i].trim().is_empty())
            .map_or(0, |i| i + 1);
        line_starts[first]
    };
    let block_end_offset = |idx: usize| -> usize {
        let last = (idx + 1..lines.len())
            .find(|&i| lines[i].trim().is_empty())
            .map_or(lines.len() - 1, |i| i - 1);
        line_starts[last] + lines[last].chars().count()
    };

    // Context: up to 64 USVs before/after, clamped to block boundaries
    let prefix_start = std::cmp::max(block_start_offset(first_line), start.saturating_sub(64));
    let suffix_end = std::cmp::min(block_end_offset(last_line), end + 64);
    let slice =
        |from: usize, to: usize| -> String { content.chars().skip(from).take(to - from).collect() };

    Ok(Anchor {
        rev,
        start,
        end,
        exact: slice(start, end),
        prefix: slice(prefix_start, start),
        suffix: slice(end, suffix_end),
    })
}

pub(crate) fn build_anchor(store: &Store, line: usize) -> Result<Anchor> {
    let (head, content) = read_clean_head(store)?;
    let lines: Vec<&str> = content.lines().collect();

    if line == 0 || line > lines.len() {
        fail!(
            InvalidInput,
            "line {} is out of range (document has {} lines)",
            line,
            lines.len()
        );
    }

    let idx = line - 1;
    let target_line = lines[idx];

    if target_line.is_empty() {
        fail!(
            InvalidInput,
            "line {} is empty; anchor requires non-empty text",
            line
        );
    }

    let start: usize = lines[..idx].iter().map(|l| l.chars().count() + 1).sum();
    let end = start + target_line.chars().count();
    anchor_for_span(head, &content, start, end)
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

/// One line describing a match at byte offset `at` of `content`: its 1-based
/// line number and up to 24 USVs of same-line context on either side.
fn describe_quote_match(content: &str, at: usize, quote: &str) -> String {
    const CONTEXT: usize = 24;
    let line_no = content[..at].matches('\n').count() + 1;
    let line_start = content[..at].rfind('\n').map_or(0, |i| i + 1);
    let match_end = at + quote.len();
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

    let exact = escape_for_display(quote, 60);
    format!(
        "line {}: {}{}[{}]{}{}",
        line_no,
        if before_cut > 0 { "…" } else { "" },
        before_text,
        exact,
        after_text,
        if after.len() > CONTEXT { "…" } else { "" },
    )
}

fn validate_quote(quote: &str, occurrence: Option<usize>) -> Result<()> {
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
        fail!(InvalidInput, "--occurrence is 1-based; 0 is not valid");
    }
    Ok(())
}

/// Build an anchor for the span of HEAD content exactly matching `quote`
/// (after canonicalization). `occurrence` (1-based) picks one match when the
/// quote occurs more than once; without it, the quote must be unique.
pub(crate) fn build_quote_anchor(
    store: &Store,
    quote: &str,
    occurrence: Option<usize>,
) -> Result<Anchor> {
    let raw_quote = canonicalize_quote_with(quote, false);
    let quote = canonicalize_quote(quote);
    // When the quote has no leading U+FEFF both forms are identical, so
    // validate up front (before touching the store). Otherwise validation
    // waits until the effective quote is chosen below.
    let has_bom = raw_quote != quote;
    if !has_bom {
        validate_quote(&quote, occurrence)?;
    }

    let (head, content) = read_clean_head(store)?;

    // Leading U+FEFF in a quote is a copied document BOM (§3.1 strips it),
    // unless HEAD really contains it as interior content: prefer the exact
    // text and fall back to the BOM-stripped quote only when it is absent.
    let quote = if raw_quote != quote && content.contains(&raw_quote) {
        raw_quote
    } else {
        quote
    };
    validate_quote(&quote, occurrence)?;

    // Count every occurrence, including overlapping ones, so an ambiguous
    // quote is never silently resolved to the first match.
    let mut matches = Vec::new();
    let mut from = 0;
    while let Some(pos) = content[from..].find(&quote) {
        let at = from + pos;
        matches.push(at);
        from = at + content[at..].chars().next().map_or(1, char::len_utf8);
    }

    let shown = display_quote(&quote);
    let byte_start = match (matches.as_slice(), occurrence) {
        ([], _) => fail!(NoMatch, "quoted text {} not found in HEAD", shown),
        ([only], None) => *only,
        (_, Some(n)) if n <= matches.len() => matches[n - 1],
        (_, Some(n)) => fail!(
            InvalidInput,
            "--occurrence {} is out of range: quoted text {} matches {} {} in HEAD",
            n,
            shown,
            matches.len(),
            if matches.len() == 1 {
                "place"
            } else {
                "places"
            }
        ),
        (_, None) => {
            const MAX_LISTED: usize = 20;
            let mut candidates: Vec<String> = matches
                .iter()
                .take(MAX_LISTED)
                .enumerate()
                .map(|(i, &at)| {
                    format!(
                        "  {}. {}",
                        i + 1,
                        describe_quote_match(&content, at, &quote)
                    )
                })
                .collect();
            if matches.len() > MAX_LISTED {
                candidates.push(format!(
                    "  … and {} more (use a longer quote to narrow it down)",
                    matches.len() - MAX_LISTED
                ));
            }
            fail!(
                Ambiguous,
                "quoted text {} matches {} places in HEAD; pass --occurrence N to pick one, \
                 or use a longer quote:\n{}",
                shown,
                matches.len(),
                candidates.join("\n")
            )
        }
    };

    let start = content[..byte_start].chars().count();
    let end = start + quote.chars().count();
    anchor_for_span(head, &content, start, end)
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
            c.get("type").and_then(|v| v.as_str()) == Some("comment")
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
/// reading and replacing it.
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

    /// Run `edit` before every working copy replacement on this thread.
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
mod tests {
    use super::*;
    use serde_json::json;
    use verso_core::store::{AuthorConfig, Config};

    const AGENT: Agent = Agent(None);

    /// A document `doc.md` with `text` committed. Its author is in its config,
    /// so the tests don't depend on the environment.
    fn doc(text: &str) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(dir.path(), "doc").unwrap();
        let author = AuthorConfig {
            name: "Ann".to_string(),
            email: "ann@example.com".to_string(),
            contributor_id: None,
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
        let id = create_suggestion(&store, 1, "ONE", AGENT).unwrap().value.id;
        fs::write(store.working_copy_path(), "two\n").unwrap();
        assert_fails(apply_suggestion(&store, &id, false, AGENT), no_match);
    }

    #[test]
    fn repeated_text_and_short_ids_are_ambiguous() {
        let (_dir, store) = doc("one\n\none\n");
        let ambiguous = ErrorKind::Ambiguous;
        assert_fails(comment(&store, quoting("one")), ambiguous);
        let id = create_suggestion(&store, 1, "ONE", AGENT).unwrap().value.id;
        assert_fails(apply_suggestion(&store, &id, false, AGENT), ambiguous);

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

        let id = create_suggestion(&store, 1, "ONE", AGENT).unwrap().value.id;
        let rejected = reject_suggestion(&store, &id, Some(" no "), AGENT).unwrap();
        assert_eq!(rejected.value.status, "rejected");
        assert_eq!(rejected.value.rejection_reason.as_deref(), Some("no"));
        assert!(rejected.value.rejected_by.is_some());
        let not_pending = ErrorKind::NotPending;
        assert_fails(apply_suggestion(&store, &id, false, AGENT), not_pending);
        assert_fails(reject_suggestion(&store, &id, None, AGENT), not_pending);
    }

    #[test]
    fn suggestions_with_detached_anchors_are_not_applied() {
        let text = "The quick brown fox jumps over the lazy dog.";
        let (_dir, store) = doc(&format!("{text}\n\nzzz\n"));
        let id = create_suggestion(&store, 1, "New.", AGENT)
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

    #[test]
    fn a_suggestion_for_another_revision_is_stale() {
        let (_dir, store) = doc("one\n");
        let id = create_suggestion(&store, 1, "ONE", AGENT).unwrap().value.id;
        let mut stored = store.read_comments().unwrap().remove(0);
        stored["anchor"]["rev"] = json!("a".repeat(64));
        store.append_comment(&stored.to_string()).unwrap();
        let stale = ErrorKind::StaleAnchor;
        assert_fails(apply_suggestion(&store, &id, false, AGENT), stale);
    }

    #[test]
    fn an_edit_made_meanwhile_is_reported() {
        let (_dir, store) = doc("one\n");
        let id = create_suggestion(&store, 1, "ONE", AGENT).unwrap().value.id;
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
            let result = create_suggestion(&store, line, "x", AGENT);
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

        let suggested = create_suggestion(&store, 3, "TWO", AGENT).unwrap().value;
        assert_eq!(suggested.anchor_state, Some(AnchorState::Attached));
        let applied = apply_suggestion(&store, &suggested.id, true, AGENT).unwrap();
        assert_eq!(applied.value.suggestion.anchor_state, None);
    }

    #[test]
    fn applying_a_suggestion_reports_everything_it_did() {
        let (_dir, store) = doc("one\n\ntwo\n");
        let suggest = |line, text| {
            let created = create_suggestion(&store, line, text, AGENT);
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

    #[test]
    fn log_reports_history_it_cannot_read() {
        let (_dir, store) = doc("one\n");
        let head = store.read_head().unwrap().unwrap();
        let root = store.read_revision(&head).unwrap().parents.remove(0);
        fs::remove_file(store.verso_dir().join("objects").join(&root)).unwrap();

        let log = |limit| log(&store, limit).unwrap();
        let outcome = log(None);
        assert_eq!(outcome.notices[0].kind, NoticeKind::History);
        let entries = serde_json::to_value(&outcome.value).unwrap();
        assert_eq!(entries[0]["revision"]["rev_id"], json!(head));
        assert_eq!(entries[0]["author"], "Ann <ann@example.com>");
        assert_eq!(entries[1]["state"], "unreadable");
        assert_eq!(entries[1]["rev_id"], json!(root));
        assert_eq!(log(Some(1)).value.len(), 1);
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
            let created = create_suggestion(&store, 1, "x", AGENT).unwrap();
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
            let id = create_suggestion(&store, 1, "ONE", AGENT).unwrap().value.id;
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
        if std::env::var_os(CHILD).is_none() {
            let name = "ops::tests::an_index_without_write_ahead_logging_is_a_notice";
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{out:?}"
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!stderr.contains("rollback journal"), "{stderr}");
            return;
        }
        let (_dir, store) = doc("one\n");
        // SQLite doesn't follow a symlink to its shared memory file.
        let shm = crate::home::verso_home_dir().unwrap().join("state.db-shm");
        std::os::unix::fs::symlink("nowhere", shm).unwrap();
        let notices = comment(&store, on_line(1)).unwrap().notices;
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].kind, NoticeKind::Index);
        assert!(
            notices[0].message.contains("rollback journal"),
            "{notices:?}"
        );
        // The index was updated all the same, and works from now on.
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
}
