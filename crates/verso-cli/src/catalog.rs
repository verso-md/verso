//! What the daemon knows about every document in the global index: a summary
//! of each, kept in memory and rebuilt from the files whenever they change.
//!
//! A document's **details** (title, `HEAD`, comment and suggestion counts,
//! recent activity) take reading its store. The Active documents' are read
//! first; the Cold ones' in the background, one at a time, so a long index
//! doesn't hold up startup.
//!
//! Changes are noticed without watching each document's files:
//!
//! - CLI commands that write a document record it in `state.db`. That and the
//!   user config are watched for as long as the daemon runs.
//! - The daemon's own routes, and the watches on documents that are open or
//!   Active, report theirs through [`crate::serve::Changes`].
//! - Anything else (`verso serve`, `git checkout`, edits to a `.md`) is found
//!   by comparing the files' times and sizes, on each `documents` query and
//!   every [`SWEEP_INTERVAL`] while someone is subscribed. The configs are
//!   read again each time, as they say what may be synced.

use anyhow::{Context, Result};
use async_graphql::{Enum, SimpleObject, Union, ID};
use chrono::{DateTime, Utc};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::broadcast;
use verso_core::annotations::compute_comments_digest;
use verso_core::canon;
use verso_core::objects::{Contributor, Revision};
use verso_core::store::{Config, FileLockGuard, Store};

use crate::consent::{Consent, Consents};
use crate::index::IndexEntry;
use crate::serve::DocRegistry;
use crate::state;
use crate::sync::{LocalState, SyncState, SyncTarget};

/// How many documents can be Active, not counting pinned ones, unless
/// `[daemon] max_active_sync` says otherwise.
pub(crate) const MAX_ACTIVE: usize = 50;
/// How many activity items are kept per document, which is also the most
/// `recentActivity` returns.
pub(crate) const MAX_ACTIVITY: usize = 50;
const SWEEP_INTERVAL: Duration = Duration::from_secs(30);
/// How long to let a burst of writes to the index finish.
const INDEX_DEBOUNCE: Duration = Duration::from_millis(50);
/// How long to wait for a document's lock. A stuck process may hold it for
/// good, and reads hold up queries and the daemon's exit.
const LOCK_TIMEOUT: Duration = Duration::from_millis(250);
/// How often to try documents again whose lock was held.
const RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// How long `Store::read_lock` waits for a held lock by default. Whatever takes
/// less, on however slow a machine, didn't wait that way.
#[cfg(test)]
pub(crate) const FULL_LOCK_WAIT: Duration = Duration::from_secs(30);
const EVENT_CAPACITY: usize = 1024;
/// The most characters of a comment or suggestion shown in activity items.
const SNIPPET_CHARS: usize = 200;

// ---------------------------------------------------------------------------
// GraphQL types
// ---------------------------------------------------------------------------

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DocumentLifecycleState {
    /// One of the most recently used documents that have a remote (50, or
    /// `[daemon] max_active_sync`), or pinned, with `setDocumentPinned` or in
    /// `[daemon] pinned`. Synced as soon as either side changes.
    Active,
    /// Any other document. If it has a remote, that is checked every 12 to 15
    /// minutes.
    Cold,
    /// Never synced in the background (`setDocumentSyncExcluded`).
    Excluded,
    /// Put away by the user (`setDocumentArchived`). Never synced in the
    /// background, whether or not it is also excluded.
    Archived,
    /// The file or its `.verso.<stem>/` directory is gone.
    Missing,
}

/// Whether the daemon sends a document's commits, comments and suggestions to
/// its remote by itself.
#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UploadState {
    /// The user allowed it, or shared the document.
    Allowed,
    /// The user hasn't decided. The remote's changes are brought in, but
    /// nothing is sent until `verso daemon allow`.
    Held,
    /// As `HELD`, and the remote was never used from this machine: it came
    /// with a copy of the document. So it isn't contacted either.
    UnknownRemote,
    /// The user decided against it (`verso daemon keep-local`).
    KeptLocal,
    /// The document or its remote has `auto_push = false`.
    Off,
    /// The document was deleted from its server, so it isn't synced at all.
    Deleted,
}

impl UploadState {
    /// For a document that syncs with `target`, given what the user decided
    /// about that.
    pub(crate) fn of(target: &SyncTarget, consent: Consent) -> Self {
        match consent.upload {
            _ if consent.is_deleted => UploadState::Deleted,
            Some(false) => UploadState::KeptLocal,
            None if !consent.is_set_up => UploadState::UnknownRemote,
            _ if !target.auto_push => UploadState::Off,
            None => UploadState::Held,
            Some(true) => UploadState::Allowed,
        }
    }
}

/// A document that waits for the user to allow uploads.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct HeldDocument {
    pub(crate) path: String,
    pub(crate) remote_url: String,
    pub(crate) doc_id: String,
    /// Whether the remote is brought in meanwhile.
    pub(crate) is_known_remote: bool,
}

/// A document on this machine.
#[derive(SimpleObject, Debug, Clone, PartialEq)]
pub(crate) struct DocumentSummary {
    /// The `<id>` in the document's page, `/d/<id>`.
    id: ID,
    /// Absolute path of the `.md` file.
    path: String,
    /// `path` for people to read: `~/...` for a file in the user's home
    /// directory.
    display_path: String,
    /// `path` as one word of a command, quoted where this machine's shell
    /// needs it.
    shell_path: String,
    /// The first heading, or the file name until the document has been read.
    title: String,
    state: DocumentLifecycleState,
    /// Whether it is excluded from syncing. `state` says so too, unless the
    /// document is Missing or Archived.
    excluded: bool,
    /// Whether it was pinned with `setDocumentPinned`. Doesn't tell about
    /// `[daemon] pinned` in the user's config, which has the same effect.
    pinned: bool,
    /// Whether `[daemon] pinned` in the user's config has it. It then stays
    /// pinned whatever `setDocumentPinned` says.
    pinned_by_config: bool,
    /// Whether the user archived it. `state` says so too, unless the document
    /// is Missing.
    archived: bool,
    /// Whether commits, comments and suggestions are sent to the remote as
    /// they are made. Null without a remote.
    upload: Option<UploadState>,
    /// The current revision's ID. Null until the document has been read.
    head: Option<String>,
    /// Whether the file's text has uncommitted changes. Its assets aren't
    /// checked. Null until the document has been read.
    dirty: Option<bool>,
    /// When the document was last opened, written by a command, or active, as
    /// far as is known. `documents` is sorted by this, latest first.
    last_used_at: Option<String>,
    /// The server the document is shared on.
    remote_url: Option<String>,
    /// Comment threads that aren't resolved. Null until the document has been
    /// read, or if its comments can't be.
    unresolved_comment_count: Option<usize>,
    /// Null in the same cases as `unresolvedCommentCount`.
    pending_suggestion_count: Option<usize>,
    /// When the latest revision, comment or suggestion was made or changed.
    last_activity_at: Option<String>,
    /// How the last sync since the daemon started left the document. Null if
    /// there was none.
    sync_state: Option<SyncState>,
    /// Why `syncState` is `REMOTE_AHEAD` or `CONFLICT`, and what to do about
    /// it.
    sync_message: Option<String>,
    /// Whether the remote had what is committed here now, comments and
    /// suggestions included, when it was last checked or synced with. Unlike
    /// `syncState`, this is also known when a check found nothing to sync.
    /// False until either was done.
    matches_remote: bool,
    /// Whether it is being synced right now.
    syncing: bool,
    /// Why the remote couldn't be checked or synced with, if the last try
    /// failed. It is tried again by itself.
    sync_error: Option<String>,
}

impl DocumentSummary {
    pub(crate) fn is_active(&self) -> bool {
        self.state == DocumentLifecycleState::Active
    }

    pub(crate) fn is_excluded(&self) -> bool {
        self.excluded
    }

    pub(crate) fn is_archived(&self) -> bool {
        self.archived
    }
}

#[derive(SimpleObject, Debug, Clone, PartialEq)]
pub(crate) struct CommentActivity {
    id: ID,
    document_id: ID,
    document_title: String,
    author: String,
    created_at: String,
    /// The start of the comment.
    snippet: String,
    /// Whether this is a reply.
    is_reply: bool,
    /// Whether the comment's thread is resolved.
    resolved: bool,
}

#[derive(SimpleObject, Debug, Clone, PartialEq)]
pub(crate) struct SuggestionActivity {
    id: ID,
    document_id: ID,
    document_title: String,
    author: String,
    created_at: String,
    /// The start of the suggested text.
    snippet: String,
    /// `pending`, `accepted`, `rejected` or `not_applicable`.
    status: String,
}

#[derive(SimpleObject, Debug, Clone, PartialEq)]
pub(crate) struct RevisionActivity {
    /// The revision's ID.
    id: ID,
    document_id: ID,
    document_title: String,
    author: String,
    created_at: String,
    message: Option<String>,
}

#[derive(Union, Debug, Clone, PartialEq)]
pub(crate) enum ActivityItem {
    Comment(CommentActivity),
    Suggestion(SuggestionActivity),
    Revision(RevisionActivity),
}

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DaemonEventType {
    /// Sent first. Changes from here on are reported, so query `documents`
    /// after this.
    Subscribed,
    DocumentAdded,
    /// Something in the document's summary changed, such as its counts being
    /// filled in, or there is new activity in it.
    DocumentUpdated,
    /// The document is no longer in the index.
    DocumentRemoved,
    /// This subscriber fell behind and some events were dropped. Query
    /// `documents` again.
    EventsMissed,
}

/// A change to the documents on this machine.
#[derive(SimpleObject, Debug, Clone)]
pub(crate) struct DaemonEvent {
    #[graphql(name = "type")]
    kind: DaemonEventType,
    /// Null for `SUBSCRIBED` and `EVENTS_MISSED`.
    document_id: Option<ID>,
    /// The document as it is now. Null for `DOCUMENT_REMOVED`, and when there
    /// is no `documentId`.
    document: Option<DocumentSummary>,
    /// What was added to the document's part of `recentActivity` since its
    /// last event, newest first. Empty when it is read for the first time.
    /// Items can also change or be deleted, which only sends the event.
    activity: Vec<ActivityItem>,
}

impl DaemonEvent {
    /// An event that isn't about a document.
    pub(crate) fn general(kind: DaemonEventType) -> Self {
        DaemonEvent {
            kind,
            document_id: None,
            document: None,
            activity: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// One document
// ---------------------------------------------------------------------------

/// Modification times and sizes of the files [`Details`] come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stamp([Option<(SystemTime, u64)>; 5]);

impl Stamp {
    /// `HEAD`'s.
    pub(crate) fn head(&self) -> Option<(SystemTime, u64)> {
        self.0[1]
    }

    /// That of `comments.jsonl`, which holds suggestions too.
    pub(crate) fn review_log(&self) -> Option<(SystemTime, u64)> {
        self.0[2]
    }

    pub(crate) fn of(store: &Store) -> Self {
        let dir = store.verso_dir();
        let stamp = |path: PathBuf| {
            let meta = std::fs::metadata(path).ok()?;
            Some((meta.modified().ok()?, meta.len()))
        };
        Stamp([
            stamp(store.working_copy_path()),
            stamp(dir.join("HEAD")),
            stamp(dir.join("comments.jsonl")),
            stamp(dir.join("contributors.jsonl")),
            stamp(dir.join("config.toml")),
        ])
    }
}

#[derive(Debug, Clone, PartialEq)]
enum ActivityKind {
    Comment { is_reply: bool },
    Suggestion { status: String },
    Revision,
}

#[derive(Debug, Clone, PartialEq)]
struct Activity {
    id: String,
    kind: ActivityKind,
    author: String,
    created_at: String,
    /// `created_at`, for sorting. `None`, which sorts as oldest, when it
    /// isn't a valid time.
    at: Option<DateTime<Utc>>,
    /// The comment, replacement or commit message.
    text: Option<String>,
    /// An unresolved comment or a pending suggestion.
    open: bool,
}

impl Activity {
    fn item(&self, document_id: &str, document_title: &str) -> ActivityItem {
        let id = ID(self.id.clone());
        let document_id = ID(document_id.to_string());
        let document_title = document_title.to_string();
        let author = self.author.clone();
        let created_at = self.created_at.clone();
        let snippet = || self.text.clone().unwrap_or_default();
        match &self.kind {
            ActivityKind::Comment { is_reply } => ActivityItem::Comment(CommentActivity {
                id,
                document_id,
                document_title,
                author,
                created_at,
                snippet: snippet(),
                is_reply: *is_reply,
                resolved: !self.open,
            }),
            ActivityKind::Suggestion { status } => ActivityItem::Suggestion(SuggestionActivity {
                id,
                document_id,
                document_title,
                author,
                created_at,
                snippet: snippet(),
                status: status.clone(),
            }),
            ActivityKind::Revision => ActivityItem::Revision(RevisionActivity {
                id,
                document_id,
                document_title,
                author,
                created_at,
                message: self.text.clone(),
            }),
        }
    }
}

/// What reading a document's store tells about it.
#[derive(Debug, Clone, PartialEq)]
struct Details {
    title: Option<String>,
    head: Option<String>,
    dirty: Option<bool>,
    /// `None` if the comments can't be read.
    comments_digest: Option<String>,
    unresolved_comments: Option<usize>,
    pending_suggestions: Option<usize>,
    last_activity: Option<DateTime<Utc>>,
    /// Newest first: the last [`MAX_ACTIVITY`] items, and the last
    /// [`MAX_ACTIVITY`] open ones.
    activity: Vec<Activity>,
    /// The IDs of all comments and suggestions, to tell which are new.
    /// `None` if they have never been read.
    review_ids: Option<HashSet<String>>,
    /// The IDs of the revisions looked at.
    revision_ids: HashSet<String>,
    /// The time of the oldest of them, if there are older ones.
    revisions_since: Option<DateTime<Utc>>,
}

impl Details {
    /// Read a document. A damaged file only leaves out what it holds; an
    /// error means another process holds the store's lock, and `budget` for
    /// waiting ran out.
    fn read(store: &Store, budget: &mut Duration) -> Result<Self> {
        let (content, head, comments, contributors) = {
            let _guard = lock_within(store, budget)?;
            (
                store.read_working_copy().ok(),
                store.read_head().ok().flatten(),
                store.read_comments().ok(),
                store.read_contributors().unwrap_or_default(),
            )
        };

        let revisions = head
            .as_deref()
            .map(|head| recent_revisions(store, head))
            .unwrap_or_default();
        let head_rev = revisions
            .iter()
            .find(|r| Some(r.rev_id.as_str()) == head.as_deref());
        let dirty = content.as_deref().zip(head_rev).map(|(content, rev)| {
            canon::content_hash(&canon::canonicalize(content)) != rev.content_hash
        });

        let records: HashMap<&str, &Contributor> =
            contributors.iter().map(|c| (c.id.as_str(), c)).collect();
        // The person's name, or "claude for Alice" for an agent. An inline name
        // is only ever the person's.
        let author = |id: &str, inline: Option<&str>| {
            let record = records.get(id);
            let name = record.map(|c| c.name.as_str()).filter(|n| !n.is_empty());
            let name = name.or(inline.filter(|n| !n.is_empty()));
            match record.and_then(|c| Some((c.agent.as_ref()?, c.email.as_str()))) {
                Some((agent, email)) => {
                    let email = Some(email).filter(|e| !e.is_empty());
                    format!("{agent} for {}", name.or(email).unwrap_or(id))
                }
                None => name.unwrap_or(id).to_string(),
            }
        };

        let mut activity: Vec<Activity> = revisions
            .iter()
            .map(|rev| Activity {
                id: rev.rev_id.clone(),
                kind: ActivityKind::Revision,
                author: author(&rev.contributor, None),
                created_at: rev.created_at.clone(),
                at: parse_time(&rev.created_at),
                text: rev.message.clone(),
                open: false,
            })
            .collect();
        let mut last_activity = activity.iter().filter_map(|a| a.at).max();

        let mut counts = None;
        if let Some(records) = &comments {
            let field = |record: &serde_json::Value, key: &str| {
                record[key].as_str().unwrap_or_default().to_string()
            };
            let resolved: HashSet<String> = records
                .iter()
                .filter(|r| field(r, "status") == "resolved")
                .map(|r| field(r, "id"))
                .collect();
            let (mut unresolved, mut pending) = (0, 0);
            for record in records {
                let status = field(record, "status");
                let (kind, open, text) = match record["type"].as_str() {
                    Some("comment") if status == "active" || status == "resolved" => {
                        // Resolving a thread changes its first comment only.
                        let is_reply = record["parent_comment_id"].is_string();
                        let open =
                            status == "active" && !resolved.contains(&field(record, "thread_id"));
                        unresolved += usize::from(open && !is_reply);
                        (ActivityKind::Comment { is_reply }, open, "body")
                    }
                    Some("suggestion") => {
                        let open = status == "pending";
                        pending += usize::from(open);
                        (ActivityKind::Suggestion { status }, open, "replacement")
                    }
                    // Deleted, or from a newer version of verso.
                    _ => continue,
                };
                let created_at = field(record, "created_at");
                let at = parse_time(&created_at);
                last_activity = last_activity
                    .max(at)
                    .max(parse_time(&field(record, "last_modified")));
                activity.push(Activity {
                    id: field(record, "id"),
                    kind,
                    author: author(
                        &field(record, "contributor"),
                        record["contributor_name"].as_str(),
                    ),
                    created_at,
                    at,
                    text: Some(field(record, text).chars().take(SNIPPET_CHARS).collect()),
                    open,
                });
            }
            counts = Some((unresolved, pending));
        }

        let review_ids = comments.as_ref().map(|records| {
            let ids = records.iter().filter_map(|r| r["id"].as_str());
            ids.map(str::to_string).collect()
        });
        activity.sort_by_key(|a| Reverse(a.at));
        let (mut kept, mut kept_open) = (0, 0);
        activity.retain(|a| {
            let keep = kept < MAX_ACTIVITY || (a.open && kept_open < MAX_ACTIVITY);
            kept += usize::from(keep);
            kept_open += usize::from(keep && a.open);
            keep
        });

        Ok(Details {
            title: content.as_deref().and_then(verso_api::title_of),
            head,
            dirty,
            comments_digest: comments.as_deref().map(compute_comments_digest),
            unresolved_comments: counts.map(|c| c.0),
            pending_suggestions: counts.map(|c| c.1),
            last_activity,
            activity,
            review_ids,
            revision_ids: revisions.iter().map(|r| r.rev_id.clone()).collect(),
            revisions_since: revisions
                .get(MAX_ACTIVITY - 1)
                .and_then(|r| parse_time(&r.created_at)),
        })
    }

    /// Whether `item`, from a later read, was added since this one. An old
    /// item that comes into view when others drop off the list wasn't.
    fn is_new(&self, item: &Activity) -> bool {
        match item.kind {
            // Revisions past the ones looked at aren't known either way.
            ActivityKind::Revision => {
                !self.revision_ids.contains(&item.id) && item.at >= self.revisions_since
            }
            _ => self
                .review_ids
                .as_ref()
                .is_some_and(|ids| !ids.contains(&item.id)),
        }
    }
}

/// [`Store::read_lock`], but giving up after [`LOCK_TIMEOUT`]. See
/// [`is_held`].
pub(crate) fn lock_briefly(store: &Store) -> Result<Option<FileLockGuard>> {
    lock_within(store, &mut LOCK_TIMEOUT.clone())
}

/// Whether an error is from giving up on a lock another process holds.
pub(crate) fn is_held(error: &anyhow::Error) -> bool {
    let error = error.downcast_ref::<std::io::Error>();
    error.is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
}

/// [`Store::read_lock`], but giving up once `budget` is used up. Takes the
/// time it waited off `budget`; with none left it still tries once.
fn lock_within(store: &Store, budget: &mut Duration) -> Result<Option<FileLockGuard>> {
    let started = Instant::now();
    let wait = *budget;
    #[cfg(test)]
    tests::LOCK_WAITS.with_borrow_mut(|waits| waits.push(wait));
    let result = match store.lock_with_timeout(wait) {
        Ok(guard) => Ok(Some(guard)),
        Err(e) if is_held(&e) => Err(e),
        // The lock file can't be written: a read-only disk, or another user's
        // document. `read_lock` handles that, but waits much longer, so wait
        // here first. This handle must be closed by then, or it would be what
        // `read_lock` waits for.
        Err(_) => std::fs::File::open(store.lock_path())
            .map_or(Ok(()), |file| {
                while let Err(std::fs::TryLockError::WouldBlock) = file.try_lock() {
                    if started.elapsed() >= wait {
                        return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(())
            })
            .and_then(|()| store.read_lock()),
    };
    *budget = wait.saturating_sub(started.elapsed());
    result
}

/// `head` and the newest of its ancestors, up to [`MAX_ACTIVITY`] in all.
/// Leaves out revisions that can't be read.
fn recent_revisions(store: &Store, head: &str) -> Vec<Revision> {
    let mut seen = HashSet::from([head.to_string()]);
    let mut waiting: HashMap<String, Revision> = HashMap::new();
    let mut newest = BinaryHeap::new();
    let mut found = Vec::new();
    let mut next = vec![head.to_string()];
    loop {
        for id in next.drain(..) {
            if let Ok(rev) = store.read_revision(&id) {
                newest.push((parse_time(&rev.created_at), id.clone()));
                waiting.insert(id, rev);
            }
        }
        let Some(rev) = newest.pop().and_then(|(_, id)| waiting.remove(&id)) else {
            return found;
        };
        next.extend(
            rev.parents
                .iter()
                .filter(|p| seen.insert((*p).clone()))
                .cloned(),
        );
        found.push(rev);
        if found.len() == MAX_ACTIVITY {
            return found;
        }
    }
}

fn format_time(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn parse_time(time: &str) -> Option<DateTime<Utc>> {
    let time = DateTime::parse_from_rfc3339(time).ok()?;
    Some(time.with_timezone(&Utc))
}

// ---------------------------------------------------------------------------
// All documents
// ---------------------------------------------------------------------------

/// An index entry, and whether its document is on disk.
#[derive(Debug)]
struct Listed {
    id: String,
    path: String,
    last_seen: Option<DateTime<Utc>>,
    excluded: bool,
    pinned: bool,
    archived: bool,
    remote: Remote,
    consent: Consent,
    /// `None` if the document isn't on disk.
    stamp: Option<Stamp>,
}

/// The server a document is shared on, and how that is known.
#[derive(Debug, Clone, Default, PartialEq)]
struct Remote {
    /// From the index, for documents whose own config can't be read.
    indexed: Option<String>,
    /// From the document's config. `None` if that can't be read.
    configured: Option<Option<SyncTarget>>,
    /// Whether that config says that the document is excluded from syncing.
    excluded: Option<bool>,
}

impl Remote {
    /// Read what the config of the document in `store` says now. Not only when
    /// the file's time or size changed: an edit can keep both.
    fn read_config(&mut self, store: &Store) {
        let config = read_config_now(store);
        self.configured = config.as_ref().map(SyncTarget::of);
        self.excluded = config.and_then(|c| c.sync.excluded);
    }

    fn url(&self) -> Option<&str> {
        match &self.configured {
            Some(target) => target.as_ref().map(|t| t.url.as_str()),
            None => self.indexed.as_deref(),
        }
    }

    fn target(&self) -> Option<&SyncTarget> {
        self.configured.as_ref()?.as_ref()
    }
}

/// A document's config, if it can be read. Doesn't take the store's lock: this
/// is read for every document at startup, and the file is replaced as a whole.
pub(crate) fn read_config_now(store: &Store) -> Option<Config> {
    let config = std::fs::read_to_string(store.verso_dir().join("config.toml")).ok()?;
    toml::from_str(&config).ok()
}

/// What a document and its remote both had, and which remote that was.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Matched {
    url: String,
    doc_id: String,
    head: Option<String>,
    comments_digest: String,
}

impl Matched {
    pub(crate) fn of(local: &LocalState) -> Self {
        Matched {
            url: local.target.url.clone(),
            doc_id: local.target.doc_id.clone(),
            head: local.head.clone(),
            comments_digest: local.comments_digest.clone(),
        }
    }
}

struct Record {
    path: String,
    /// When it was last written by a command, or opened.
    last_seen: Option<DateTime<Utc>>,
    excluded: bool,
    pinned: bool,
    /// Whether [`Limits::pinned`] has it, as of the last [`update_states`].
    pinned_by_config: bool,
    archived: bool,
    remote: Remote,
    /// What the daemon may do with the remote in the document's config.
    consent: Consent,
    state: DocumentLifecycleState,
    details: Option<Details>,
    /// The files' state when `details` were read.
    stamp: Option<Stamp>,
    /// When `details` were read, as a [`Catalog::reads`] number.
    read: u64,
    sync_state: Option<SyncState>,
    sync_message: Option<String>,
    /// What the remote was found to share with the document when it was last
    /// checked or synced with, if they were the same.
    matched: Option<Matched>,
    /// When the last sync ended.
    synced_at: Option<Instant>,
    syncing: bool,
    sync_error: Option<String>,
}

impl Record {
    fn is_missing(&self) -> bool {
        self.state == DocumentLifecycleState::Missing
    }

    /// Whether background sync may sync it.
    fn is_syncable(&self) -> bool {
        // With a config that can't be read, only for the error to be shown.
        let may_contact = self.remote.target().is_none() || self.consent.may_contact();
        !self.is_missing()
            && !self.excluded
            && !self.archived
            && self.remote.url().is_some()
            && may_contact
    }

    fn upload(&self) -> Option<UploadState> {
        Some(UploadState::of(self.remote.target()?, self.consent))
    }

    fn syncable(&self, id: &str) -> Syncable {
        Syncable {
            id: id.to_string(),
            path: self.path.clone(),
            is_active: self.state == DocumentLifecycleState::Active,
            may_upload: self.consent.may_upload(),
            stamp: self.stamp.clone(),
        }
    }

    /// Ignores times after `now`: something dated by a wrong clock would
    /// otherwise keep its document first for years.
    fn last_used(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let activity = self.details.as_ref().and_then(|d| d.last_activity);
        let past = |at: &DateTime<Utc>| *at <= now;
        self.last_seen.filter(past).max(activity.filter(past))
    }

    /// Whether the document and its remote are still what they were when they
    /// were found to be the same.
    fn matches_remote(&self) -> bool {
        let (Some(matched), Some(target)) = (&self.matched, self.remote.target()) else {
            return false;
        };
        matched.url == target.url
            && matched.doc_id == target.doc_id
            // Nothing says that a document not read yet has changed.
            && self.details.as_ref().is_none_or(|d| {
                d.head == matched.head
                    && d.comments_digest.as_ref() == Some(&matched.comments_digest)
            })
    }

    fn title(&self) -> String {
        let title = self.details.as_ref().and_then(|d| d.title.clone());
        title.unwrap_or_else(|| {
            let name = Path::new(&self.path).file_name().unwrap_or_default();
            name.to_string_lossy().into_owned()
        })
    }

    fn summary(&self, id: &str) -> DocumentSummary {
        let details = self.details.as_ref();
        DocumentSummary {
            id: ID(id.to_string()),
            path: self.path.clone(),
            display_path: crate::home::display_path(&self.path),
            shell_path: crate::cli::quote_for_shell(&self.path, cfg!(windows)),
            title: self.title(),
            state: self.state,
            excluded: self.excluded,
            pinned: self.pinned,
            pinned_by_config: self.pinned_by_config,
            archived: self.archived,
            upload: self.upload(),
            head: details.and_then(|d| d.head.clone()),
            dirty: details.and_then(|d| d.dirty),
            last_used_at: self.last_used(Utc::now()).map(format_time),
            remote_url: self.remote.url().map(crate::settings::redacted),
            unresolved_comment_count: details.and_then(|d| d.unresolved_comments),
            pending_suggestion_count: details.and_then(|d| d.pending_suggestions),
            last_activity_at: details.and_then(|d| d.last_activity).map(format_time),
            sync_state: self.sync_state,
            sync_message: self.sync_message.clone(),
            matches_remote: self.matches_remote(),
            syncing: self.syncing,
            sync_error: self.sync_error.clone(),
        }
    }
}

type Records = HashMap<String, Record>;

/// `[daemon]` in the user config, as far as it decides what is Active.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Limits {
    max_active: usize,
    /// Canonical paths, as in the index.
    pinned: HashSet<String>,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_active: MAX_ACTIVE,
            pinned: HashSet::new(),
        }
    }
}

impl Limits {
    fn new(config: &crate::cli::UserDaemonConfig) -> Self {
        let mut pinned = HashSet::new();
        for path in config.pinned.iter().flatten() {
            let path = crate::home::expand_tilde(path);
            if path.is_absolute() {
                pinned.insert(crate::index::canonical_entry_path(&path.to_string_lossy()));
            } else {
                eprintln!(
                    "warning: ignoring {:?} in [daemon] pinned: not an absolute path",
                    path.display()
                );
            }
        }
        Limits {
            max_active: config.max_active_sync.unwrap_or(MAX_ACTIVE),
            pinned,
        }
    }
}

/// The user config's content when [`Limits`] were read from it, or why there
/// was none. Not its time and size: an edit can keep both.
type ConfigContent = std::result::Result<Vec<u8>, std::io::ErrorKind>;

/// Work out which documents the config pins, and which are Active. Returns
/// those for which either changed.
fn update_states(records: &mut Records, limits: &Limits) -> Vec<String> {
    let mut changed = HashSet::new();
    for (id, record) in records.iter_mut() {
        let is_pinned = limits.pinned.contains(&record.path);
        if record.pinned_by_config != is_pinned {
            record.pinned_by_config = is_pinned;
            changed.insert(id.clone());
        }
    }
    let now = Utc::now();
    let mut shared: Vec<(Option<DateTime<Utc>>, &String)> = records
        .iter()
        .filter(|(_, r)| r.is_syncable())
        .map(|(id, r)| (r.last_used(now), id))
        .collect();
    shared.sort_unstable_by(|a, b| b.cmp(a));
    // Pinned ones come on top of the limit.
    let (pinned, others): (Vec<_>, Vec<_>) = shared
        .into_iter()
        .partition(|(_, id)| records[*id].pinned || records[*id].pinned_by_config);
    let active: HashSet<String> = pinned
        .into_iter()
        .chain(others.into_iter().take(limits.max_active))
        .map(|(_, id)| id.clone())
        .collect();

    for (id, record) in records.iter_mut().filter(|(_, r)| !r.is_missing()) {
        let state = match active.contains(id) {
            _ if record.archived => DocumentLifecycleState::Archived,
            _ if record.excluded => DocumentLifecycleState::Excluded,
            true => DocumentLifecycleState::Active,
            false => DocumentLifecycleState::Cold,
        };
        if record.state != state {
            record.state = state;
            changed.insert(id.clone());
        }
    }
    changed.into_iter().collect()
}

/// How many documents there are, for `daemonStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Totals {
    pub(crate) documents: usize,
    pub(crate) active: usize,
    /// Documents on disk that haven't been read yet.
    pub(crate) unread: usize,
}

/// A document that background sync may sync.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Syncable {
    pub(crate) id: String,
    pub(crate) path: String,
    pub(crate) is_active: bool,
    /// Whether the user agreed to uploads.
    pub(crate) may_upload: bool,
    /// The files' state when they were last read. `None` if they haven't been.
    pub(crate) stamp: Option<Stamp>,
}

pub(crate) struct Catalog {
    registry: Arc<DocRegistry>,
    limits: Mutex<(ConfigContent, Limits)>,
    /// Signalled when [`Self::syncable`] may have changed.
    changed: tokio::sync::Notify,
    /// Never held while reading files.
    records: Mutex<Records>,
    /// Held during [`Self::refresh`], so an older look at the index can't
    /// overwrite a newer one.
    refreshing: Mutex<()>,
    /// Numbers reads of documents, so that of two at once the one that
    /// started later wins.
    reads: AtomicU64,
    /// Documents whose lock was held at the last read.
    locked: Mutex<HashSet<String>>,
    events: broadcast::Sender<DaemonEvent>,
    /// Signalled when there may be documents to read in the background.
    unread: tokio::sync::Notify,
}

impl Catalog {
    pub(crate) fn new(registry: Arc<DocRegistry>) -> Arc<Self> {
        Arc::new(Catalog {
            registry,
            // What there is without a config.
            limits: Mutex::new((Err(std::io::ErrorKind::NotFound), Limits::default())),
            changed: tokio::sync::Notify::new(),
            records: Mutex::default(),
            refreshing: Mutex::default(),
            reads: AtomicU64::new(1),
            locked: Mutex::default(),
            events: broadcast::channel(EVENT_CAPACITY).0,
            unread: tokio::sync::Notify::new(),
        })
    }

    /// Load the index and keep up with changes, for as long as the process
    /// runs.
    pub(crate) fn start(self: &Arc<Self>) {
        tokio::spawn(self.clone().follow_changes());
        tokio::spawn(self.clone().read_in_background());
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events.subscribe()
    }

    /// Every document, most recently used first.
    pub(crate) fn summaries(&self) -> Vec<DocumentSummary> {
        let records = self.records.lock().unwrap();
        let mut sorted: Vec<_> = records.iter().collect();
        let now = Utc::now();
        sorted.sort_by_key(|(id, r)| (Reverse(r.last_used(now)), *id));
        sorted.into_iter().map(|(id, r)| r.summary(id)).collect()
    }

    /// The last `limit` revisions, comments and suggestions, newest first,
    /// among the documents read so far that aren't archived.
    pub(crate) fn recent_activity(&self, limit: usize, open_only: bool) -> Vec<ActivityItem> {
        let records = self.records.lock().unwrap();
        let mut found: Vec<(&String, &Record, &Activity)> = records
            .iter()
            .filter(|(_, r)| !r.archived)
            .filter_map(|(id, r)| Some((id, r, r.details.as_ref()?)))
            .flat_map(|(id, r, d)| d.activity.iter().map(move |a| (id, r, a)))
            .filter(|(_, _, a)| a.open || !open_only)
            .collect();
        found.sort_by_key(|(id, _, a)| (Reverse(a.at), *id));
        found
            .into_iter()
            .take(limit)
            .map(|(id, r, a)| a.item(id, &r.title()))
            .collect()
    }

    pub(crate) fn totals(&self) -> Totals {
        let records = self.records.lock().unwrap();
        let count = |f: fn(&Record) -> bool| records.values().filter(|r| f(r)).count();
        Totals {
            documents: records.len(),
            active: count(|r| r.state == DocumentLifecycleState::Active),
            unread: count(|r| !r.is_missing() && r.details.is_none()),
        }
    }

    /// Add the document at `path` to the index, and read it.
    pub(crate) fn register(&self, path: &Path) -> Result<DocumentSummary> {
        // Relative to the daemon's directory, which the caller doesn't know.
        anyhow::ensure!(
            path.is_absolute(),
            "path is not absolute: {}",
            path.display()
        );
        let docs = self.registry.register(&[path.to_path_buf()])?;
        let id = &docs.first().context("nothing was registered")?.local_id;
        self.reread(id)
    }

    /// The Missing document `id` is now at `path`, which may start with `~/`:
    /// see [`crate::index::relocate`], also for `only_if_same`.
    pub(crate) fn relocate(
        &self,
        id: &str,
        path: &str,
        only_if_same: bool,
    ) -> Result<DocumentSummary> {
        let path = crate::home::expand_tilde(path);
        // Relative to the daemon's directory, which the caller doesn't know.
        anyhow::ensure!(
            path.is_absolute(),
            "path is not absolute: {}",
            path.display()
        );
        crate::index::relocate(id, &path, only_if_same)?.context("document not found")?;
        self.reread(id)
    }

    /// The document `id`, after a change to its row in the index.
    fn reread(&self, id: &str) -> Result<DocumentSummary> {
        self.refresh()?;
        self.read(id);
        self.summary(id).context("the document is not in the index")
    }

    /// The documents that wait for the user to allow uploads, most recently
    /// used first.
    pub(crate) fn held(&self) -> Vec<HeldDocument> {
        let records = self.records.lock().unwrap();
        let waits = |r: &Record| {
            let upload = r.upload();
            let is_undecided =
                matches!(upload, Some(UploadState::Held | UploadState::UnknownRemote));
            is_undecided && !r.is_missing() && !r.excluded && !r.archived
        };
        let mut held: Vec<_> = records.iter().filter(|(_, r)| waits(r)).collect();
        let now = Utc::now();
        held.sort_by_key(|(id, r)| (Reverse(r.last_used(now)), *id));
        held.into_iter()
            .filter_map(|(_, r)| {
                let target = r.remote.target()?;
                Some(HeldDocument {
                    path: r.path.clone(),
                    remote_url: target.url.clone(),
                    doc_id: target.doc_id.clone(),
                    is_known_remote: r.consent.is_set_up,
                })
            })
            .collect()
    }

    /// The documents that background sync may sync: those on disk that have
    /// a remote it may contact, and aren't excluded or archived.
    pub(crate) fn syncable(&self) -> Vec<Syncable> {
        let records = self.records.lock().unwrap();
        let syncable = records.iter().filter(|(_, r)| r.is_syncable());
        syncable.map(|(id, r)| r.syncable(id)).collect()
    }

    /// The document `id`, if it is one of [`Self::syncable`].
    pub(crate) fn syncable_one(&self, id: &str) -> Option<Syncable> {
        let records = self.records.lock().unwrap();
        let record = records.get(id).filter(|r| r.is_syncable())?;
        Some(record.syncable(id))
    }

    /// Wait until [`Self::syncable`] may have changed.
    pub(crate) async fn changed(&self) {
        self.changed.notified().await;
    }

    pub(crate) fn summary(&self, id: &str) -> Option<DocumentSummary> {
        let records = self.records.lock().unwrap();
        records.get(id).map(|r| r.summary(id))
    }

    pub(crate) fn sync_started(&self, id: &str) {
        self.update_sync(id, |r| r.syncing = true);
    }

    /// Record how a sync left the document `id`, why if it was held back, and
    /// what the two sides have if they are the same now.
    pub(crate) fn synced(
        &self,
        id: &str,
        state: SyncState,
        message: Option<String>,
        matched: Option<Matched>,
    ) {
        // The sync may have changed the document. First, or `matched` would be
        // compared with how it was before.
        self.read(id);
        self.update_sync(id, |r| {
            r.syncing = false;
            r.sync_error = None;
            r.sync_state = Some(state);
            r.sync_message = message;
            r.matched = matched;
            r.synced_at = Some(Instant::now());
        });
    }

    /// Record that a sync failed. It may still have changed the document, as
    /// a retry does after merging.
    pub(crate) fn sync_failed(&self, id: &str, error: String) {
        self.update_sync(id, |r| {
            r.syncing = false;
            r.sync_error = Some(error);
            r.synced_at = Some(Instant::now());
        });
        self.read(id);
    }

    /// Record that a sync ended which was of the files the document `id` had
    /// before it was relocated.
    pub(crate) fn sync_dropped(&self, id: &str) {
        self.update_sync(id, |r| r.syncing = false);
    }

    /// Record what the document and its remote both have, if they were found
    /// to be the same, or why the remote couldn't be checked. `since` is when the check
    /// began: what a sync found after that is newer. Ignored if the document
    /// has another remote than `checked` by now. Returns whether it was used.
    pub(crate) fn remote_checked(
        &self,
        id: &str,
        since: Instant,
        checked: &SyncTarget,
        found: Result<Option<Matched>, String>,
    ) -> bool {
        let mut is_used = false;
        self.update_sync(id, |r| {
            let is_other = |t: &SyncTarget| t.url != checked.url || t.doc_id != checked.doc_id;
            if r.remote.target().is_some_and(is_other)
                || r.syncing
                || r.synced_at.is_some_and(|at| at > since)
            {
                return;
            }
            is_used = true;
            match found {
                Ok(matched) => {
                    r.matched = matched;
                    r.sync_error = None;
                }
                Err(error) => r.sync_error = Some(error),
            }
        });
        is_used
    }

    fn update_sync(&self, id: &str, update: impl FnOnce(&mut Record)) {
        let mut records = self.records.lock().unwrap();
        if let Some(record) = records.get_mut(id) {
            let before = record.summary(id);
            update(record);
            let summary = record.summary(id);
            if summary != before {
                let kind = DaemonEventType::DocumentUpdated;
                self.send(kind, id, Some(summary), Vec::new());
            }
        }
    }

    /// Bring everything up to date with the index and the files, except that
    /// Cold documents not read before are left to the background.
    pub(crate) fn refresh(&self) -> Result<()> {
        let _guard = self.refreshing.lock().unwrap();
        self.registry.refresh()?;
        self.read_limits();
        self.update_index(&self.registry.indexed(), &self.registry.consents());
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_max_active(&self, max_active: usize) {
        self.limits.lock().unwrap().1.max_active = max_active;
    }

    /// Read `[daemon]` in the user config again if the file changed.
    fn read_limits(&self) {
        let content = crate::home::config_path()
            .ok_or(std::io::ErrorKind::NotFound)
            .and_then(|path| std::fs::read(path).map_err(|e| e.kind()));
        let mut limits = self.limits.lock().unwrap();
        if limits.0 == content {
            return;
        }
        limits.0 = content;
        // Not read again: it could be another content by now, or none.
        match crate::cli::parse_daemon_config(&limits.0) {
            Ok(config) => limits.1 = Limits::new(&config),
            Err(e) => eprintln!("warning: {e:#}; keeping the [daemon] settings from before"),
        }
    }

    fn update_index(&self, entries: &[IndexEntry], consents: &Consents) {
        // For all documents together, so many held locks don't add up. Those
        // are read again in the background.
        let mut budget = LOCK_TIMEOUT;
        for id in self.apply_index(self.look_up(entries, consents)) {
            self.read_within(&id, &mut budget);
        }
        // Reading a document can change when it was last used, and so which
        // ones are Active.
        let mut tried = HashSet::new();
        loop {
            let unread = self.unread_ids(true);
            let Some(id) = unread.into_iter().find(|id| tried.insert(id.clone())) else {
                break;
            };
            self.read_within(&id, &mut budget);
        }
        self.unread.notify_one();
        self.changed.notify_one();
    }

    /// Look up each entry's document on disk, and make sure the registry has
    /// those that are there: it looks for missing ones only now and then, and
    /// a listed document has to open.
    fn look_up(&self, entries: &[IndexEntry], consents: &Consents) -> Vec<Listed> {
        let mut listed = list(entries);
        for doc in listed.iter_mut().filter(|d| d.stamp.is_some()) {
            let Ok(store) = Store::open_for_file(Path::new(&doc.path)) else {
                continue;
            };
            doc.remote.read_config(&store);
            // Rather than what the index says, which is about the path.
            doc.excluded = doc.remote.excluded.unwrap_or(doc.excluded);
            if let Some(target) = doc.remote.target() {
                doc.consent = consents.get(&target.url, &target.doc_id);
            }
            self.registry.add_indexed(&doc.id, &doc.path, store);
        }
        listed
    }

    /// Update the records from the index. Returns the documents whose details
    /// are out of date.
    fn apply_index(&self, listed: Vec<Listed>) -> Vec<String> {
        let mut records = self.records.lock().unwrap();
        let mut stale = Vec::new();
        let mut added = Vec::new();
        // Documents that may need an event, as they were.
        let mut before: HashMap<String, DocumentSummary> = HashMap::new();

        let ids: HashSet<&str> = listed.iter().map(|l| l.id.as_str()).collect();
        let gone: Vec<String> = records
            .keys()
            .filter(|id| !ids.contains(id.as_str()))
            .cloned()
            .collect();
        for id in gone {
            records.remove(&id);
            self.send(DaemonEventType::DocumentRemoved, &id, None, Vec::new());
        }

        for doc in listed {
            let missing = doc.stamp.is_none();
            let Some(record) = records.get_mut(&doc.id) else {
                let state = match missing {
                    true => DocumentLifecycleState::Missing,
                    false => DocumentLifecycleState::Cold,
                };
                added.push(doc.id.clone());
                records.insert(
                    doc.id,
                    Record {
                        path: doc.path,
                        last_seen: doc.last_seen,
                        excluded: doc.excluded,
                        pinned: doc.pinned,
                        // `update_states` finds out.
                        pinned_by_config: false,
                        archived: doc.archived,
                        remote: doc.remote,
                        consent: doc.consent,
                        state,
                        details: None,
                        stamp: None,
                        read: 0,
                        sync_state: None,
                        sync_message: None,
                        matched: None,
                        synced_at: None,
                        syncing: false,
                        sync_error: None,
                    },
                );
                continue;
            };
            let moved = record.path != doc.path;
            if moved
                || missing != record.is_missing()
                || record.remote != doc.remote
                || record.consent != doc.consent
                || record.excluded != doc.excluded
                || record.pinned != doc.pinned
                || record.archived != doc.archived
                || record.last_seen != doc.last_seen
            {
                before.insert(doc.id.clone(), record.summary(&doc.id));
            }
            record.path = doc.path;
            record.last_seen = doc.last_seen;
            record.excluded = doc.excluded;
            record.pinned = doc.pinned;
            record.archived = doc.archived;
            record.remote = doc.remote;
            record.consent = doc.consent;
            if moved {
                // What was known is about the files at the old path.
                record.sync_state = None;
                record.sync_message = None;
                record.sync_error = None;
            }
            if moved || missing {
                record.details = None;
                record.stamp = None;
                // A read that has already started is of the old file.
                record.read = self.reads.fetch_add(1, Ordering::Relaxed);
            }
            if missing {
                record.state = DocumentLifecycleState::Missing;
            } else if record.is_missing() {
                record.state = DocumentLifecycleState::Cold;
            }
            if record.details.is_some() && record.stamp != doc.stamp {
                stale.push(doc.id);
            }
        }

        for (id, record) in records.iter() {
            if let Some(doc) = self.registry.get(id) {
                doc.set_background_synced(record.is_syncable());
            }
        }
        let restated = update_states(&mut records, &self.limits.lock().unwrap().1);
        for id in &added {
            let summary = records[id].summary(id);
            self.send(DaemonEventType::DocumentAdded, id, Some(summary), vec![]);
        }
        let updated: HashSet<&String> = restated
            .iter()
            .filter(|id| !added.contains(id))
            .chain(before.keys())
            .collect();
        for id in updated {
            let summary = records[id].summary(id);
            if before.get(id) != Some(&summary) {
                self.send(DaemonEventType::DocumentUpdated, id, Some(summary), vec![]);
            }
        }
        stale
    }

    /// Read a document again, and announce what changed.
    fn read(&self, id: &str) {
        self.read_within(id, &mut LOCK_TIMEOUT.clone());
    }

    /// [`Self::read`], waiting no longer than `budget` for the store's lock.
    fn read_within(&self, id: &str, budget: &mut Duration) {
        let read = self.reads.fetch_add(1, Ordering::Relaxed);
        let path = match self.records.lock().unwrap().get(id) {
            Some(record) if !record.is_missing() => Some(record.path.clone()),
            _ => None,
        };
        // Without a store, it is gone since the last refresh. The next one
        // will notice.
        let store = path.and_then(|p| Store::open_for_file(Path::new(&p)).ok());
        let Some(store) = store else {
            self.locked.lock().unwrap().remove(id);
            return;
        };
        // Taken before reading: a write during the read counts as a change.
        let stamp = Stamp::of(&store);
        // One bad document must not stop the daemon from following the others.
        let details = std::panic::AssertUnwindSafe(|| Details::read(&store, budget));
        let details = std::panic::catch_unwind(details)
            .unwrap_or_else(|_| anyhow::bail!("reading it panicked"));
        match details {
            Ok(details) => {
                self.locked.lock().unwrap().remove(id);
                self.set_details(id, read, stamp, details);
            }
            Err(e) => {
                // Said once, not on every try.
                if self.locked.lock().unwrap().insert(id.to_string()) {
                    let path = store.working_copy_path();
                    eprintln!("warning: could not read {}: {e:#}", path.display());
                }
            }
        }
    }

    fn set_details(&self, id: &str, read: u64, stamp: Stamp, mut details: Details) {
        let mut records = self.records.lock().unwrap();
        let Some(record) = records.get_mut(id).filter(|r| r.read < read) else {
            return;
        };
        let before = record.summary(id);
        let old = record.details.take();
        if let Some(old) = &old {
            if details.review_ids.is_none() {
                details.review_ids.clone_from(&old.review_ids);
            }
        }
        // Also when an item changed or is gone.
        let is_changed = old.as_ref().is_none_or(|o| o.activity != details.activity);
        record.details = Some(details);
        record.stamp = Some(stamp);
        record.read = read;

        let restated = update_states(&mut records, &self.limits.lock().unwrap().1);
        let record = &records[id];
        let summary = record.summary(id);
        let activity = old.map_or_else(Vec::new, |old| {
            let items = record.details.iter().flat_map(|d| &d.activity);
            items
                .filter(|a| old.is_new(a))
                .map(|a| a.item(id, &summary.title))
                .collect()
        });
        if summary != before || is_changed {
            let kind = DaemonEventType::DocumentUpdated;
            self.send(kind, id, Some(summary), activity);
        }
        self.changed.notify_one();
        for other in restated.iter().filter(|other| *other != id) {
            let summary = records[other].summary(other);
            self.send(
                DaemonEventType::DocumentUpdated,
                other,
                Some(summary),
                vec![],
            );
        }
    }

    /// Call with `records` locked, so events go out in the order of the
    /// changes they are about.
    fn send(
        &self,
        kind: DaemonEventType,
        id: &str,
        document: Option<DocumentSummary>,
        activity: Vec<ActivityItem>,
    ) {
        // Fails when nobody is subscribed.
        let _ = self.events.send(DaemonEvent {
            kind,
            document_id: Some(ID(id.to_string())),
            document,
            activity,
        });
    }

    /// Documents on disk that haven't been read, most recently used first.
    fn unread_ids(&self, active_only: bool) -> Vec<String> {
        let records = self.records.lock().unwrap();
        let now = Utc::now();
        let mut unread: Vec<_> = records
            .iter()
            .filter(|(_, r)| !r.is_missing() && r.details.is_none())
            .filter(|(_, r)| !active_only || r.state == DocumentLifecycleState::Active)
            .map(|(id, r)| (Reverse(r.last_used(now)), id.clone()))
            .collect();
        unread.sort_unstable();
        unread.into_iter().map(|(_, id)| id).collect()
    }

    fn is_unread(&self, id: &str) -> bool {
        let records = self.records.lock().unwrap();
        records.get(id).is_some_and(|r| r.details.is_none())
    }

    async fn read_in_background(self: Arc<Self>) {
        loop {
            self.unread.notified().await;
            for id in self.unread_ids(false) {
                // One blocking task each, as the process waits for running
                // ones when it stops.
                let catalog = self.clone();
                let read = tokio::task::spawn_blocking(move || {
                    if catalog.is_unread(&id) {
                        catalog.read(&id);
                    }
                });
                if let Err(e) = read.await {
                    eprintln!("warning: could not read a document: {e}");
                }
            }
        }
    }

    async fn follow_changes(self: Arc<Self>) {
        // Watched before it is first read, so no write goes unnoticed.
        let (_watcher, mut index_changed) = match crate::home::verso_home_dir()
            .context("no home directory")
            .and_then(|dir| watch_index(&dir))
        {
            Ok((watcher, changed)) => (Some(watcher), changed),
            Err(e) => {
                eprintln!("warning: not watching the document index: {e:#}");
                // The sweep still runs. Never ready, as its sender is gone.
                (None, tokio::sync::mpsc::channel(1).1)
            }
        };
        self.refresh_in_background().await;

        let mut sweep = tokio::time::interval(SWEEP_INTERVAL);
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut retry = tokio::time::interval(RETRY_INTERVAL);
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                Some(()) = index_changed.recv() => {
                    tokio::time::sleep(INDEX_DEBOUNCE).await;
                    while index_changed.try_recv().is_ok() {}
                    self.refresh_in_background().await;
                }
                ids = self.registry.changes().next() => {
                    self.read_each(ids.clone()).await;
                    if self.is_config_changed(&ids) {
                        self.refresh_in_background().await;
                    }
                }
                _ = retry.tick() => {
                    let locked = self.locked.lock().unwrap().clone();
                    self.read_each(locked).await;
                }
                _ = sweep.tick() => {
                    if self.events.receiver_count() > 0 {
                        self.refresh_in_background().await;
                    }
                }
            }
        }
    }

    /// Whether the config of one of the documents `ids` says something else
    /// than when the last refresh read it, such as after an edit by hand.
    fn is_config_changed(&self, ids: &HashSet<String>) -> bool {
        let known: Vec<_> = {
            let records = self.records.lock().unwrap();
            let known = ids.iter().filter_map(|id| records.get(id));
            known.map(|r| (r.path.clone(), r.remote.clone())).collect()
        };
        known.iter().any(|(path, then)| {
            let Ok(store) = Store::open_for_file(Path::new(path)) else {
                return false;
            };
            let mut now = then.clone();
            now.read_config(&store);
            now != *then
        })
    }

    async fn read_each(self: &Arc<Self>, ids: HashSet<String>) {
        // One blocking task each, as in `read_in_background`.
        for id in ids {
            let catalog = self.clone();
            if let Err(e) = tokio::task::spawn_blocking(move || catalog.read(&id)).await {
                eprintln!("warning: could not read a document: {e}");
            }
        }
    }

    async fn refresh_in_background(self: &Arc<Self>) {
        let catalog = self.clone();
        let refreshed = tokio::task::spawn_blocking(move || catalog.refresh()).await;
        match refreshed {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("warning: {e:#}"),
            Err(e) => eprintln!("warning: could not refresh the documents: {e}"),
        }
    }
}

/// Find each entry's document on disk. Leaves out what its config says.
fn list(entries: &[IndexEntry]) -> Vec<Listed> {
    entries
        .iter()
        .map(|entry| {
            let store = Store::open_for_file(Path::new(&entry.path))
                .ok()
                .filter(|s| s.working_copy_path().exists());
            Listed {
                id: entry.local_id.clone(),
                path: entry.path.clone(),
                last_seen: parse_time(&entry.last_seen)
                    .max(entry.last_opened.as_deref().and_then(parse_time)),
                excluded: entry.excluded,
                pinned: entry.pinned,
                archived: entry.archived,
                remote: Remote {
                    indexed: entry.remote_url.clone(),
                    ..Remote::default()
                },
                consent: Consent::default(),
                stamp: store.as_ref().map(Stamp::of),
            }
        })
        .collect()
}

/// Watch `state.db` in `dir`, its write-ahead log, where most commits go, and
/// the user config, which can pin documents.
/// The channel holds one signal, which stands for any number of changes.
/// Dropping the watcher stops it.
fn watch_index(
    dir: &Path,
) -> Result<(notify::RecommendedWatcher, tokio::sync::mpsc::Receiver<()>)> {
    use notify::event::{AccessKind, AccessMode, EventKind};
    use notify::Watcher;

    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        // An error can mean lost events.
        let changed = event.map_or(true, |event| {
            // inotify also reports reads, such as our own.
            let is_read = matches!(event.kind, EventKind::Access(k) if k != AccessKind::Close(AccessMode::Write));
            // By name: the directory may be reported by another path.
            let names = [state::DB_FILE, state::WAL_FILE, crate::home::CONFIG_FILE];
            let is_ours = |p: &PathBuf| p.file_name().is_some_and(|n| names.iter().any(|&name| n == name));
            !is_read && (event.need_rescan() || event.paths.iter().any(is_ours))
        });
        if changed {
            let _ = tx.try_send(());
        }
    })?;
    // The directory, as the files come and go.
    watcher.watch(dir, notify::RecursiveMode::NonRecursive)?;
    Ok((watcher, rx))
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// How long each `lock_within` on this thread was allowed to wait, so
        /// that tests needn't time it.
        pub(super) static LOCK_WAITS: std::cell::RefCell<Vec<Duration>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    struct Docs {
        dir: tempfile::TempDir,
        catalog: Arc<Catalog>,
    }

    impl Docs {
        fn new() -> Self {
            Docs {
                dir: tempfile::tempdir().unwrap(),
                catalog: Catalog::new(DocRegistry::daemon()),
            }
        }

        fn store(&self, id: &str) -> Store {
            if let Ok(store) = Store::open_for_file(&self.dir.path().join(format!("{id}.md"))) {
                return store;
            }
            let store = Store::init(self.dir.path(), id).unwrap();
            store.overwrite_working_copy(&format!("# {id}\n")).unwrap();
            store
        }

        /// An entry last seen on `day`, creating its document.
        fn entry(&self, id: &str, day: usize, remote: bool) -> IndexEntry {
            let store = self.store(id);
            let url = "https://me:secret@vso.example".to_string();
            if remote {
                let mut config = store.read_config().unwrap();
                let origin = verso_core::store::RemoteConfig {
                    url: url.clone(),
                    doc_id: "abcdefghijkl".into(),
                    ..Default::default()
                };
                config.remotes.insert("origin".into(), origin);
                store.write_config(&config).unwrap();
            }
            IndexEntry {
                path: store.working_copy_path().to_string_lossy().into_owned(),
                slug: id.to_string(),
                last_seen: at_day(day),
                local_id: id.to_string(),
                doc_id: None,
                remote_url: remote.then_some(url),
                last_opened: None,
                excluded: false,
                pinned: false,
                archived: false,
            }
        }

        fn load(&self, entries: &[IndexEntry]) {
            let consents = Consents::allowing(&[("https://me:secret@vso.example", "abcdefghijkl")]);
            self.catalog.update_index(entries, &consents);
        }

        fn get(&self, id: &str) -> DocumentSummary {
            let all = self.catalog.summaries();
            all.into_iter().find(|d| d.id.as_str() == id).unwrap()
        }
    }

    fn at_day(day: usize) -> String {
        let start = DateTime::parse_from_rfc3339("2026-01-01T00:00:00.000Z").unwrap();
        let at = start + chrono::Duration::days(day as i64);
        at.with_timezone(&Utc)
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string()
    }

    fn comment(store: &Store, id: &str, day: usize, status: &str, reply_to: Option<&str>) {
        let record = serde_json::json!({
            "id": id, "type": "comment", "thread_id": reply_to.unwrap_or(id),
            "parent_comment_id": reply_to, "contributor": "c1", "contributor_name": "Ada",
            "body": format!("body of {id}"), "status": status,
            "created_at": at_day(day), "last_modified": at_day(day),
        });
        store.append_comment(&record.to_string()).unwrap();
    }

    fn suggestion(store: &Store, id: &str, day: usize, status: &str) {
        let record = serde_json::json!({
            "id": id, "type": "suggestion", "contributor": "c1", "replacement": "new",
            "status": status, "created_at": at_day(day), "last_modified": at_day(day),
        });
        store.append_comment(&record.to_string()).unwrap();
    }

    fn commit(store: &Store, parents: Vec<String>, text: &str, day: usize) -> String {
        let content = canon::canonicalize(text);
        let content_hash = canon::content_hash(&content);
        store
            .store_object(&content_hash, content.as_bytes())
            .unwrap();
        let rev = Revision {
            rev_id: Revision::compute_id(&parents, "c1", Some(text), &content_hash, &[]),
            parents,
            contributor: "c1".into(),
            message: Some(text.into()),
            content_hash,
            assets: vec![],
            created_at: at_day(day),
            session: None,
        };
        store.store_revision(&rev).unwrap();
        store.write_head(&rev.rev_id).unwrap();
        store.overwrite_working_copy(&content).unwrap();
        rev.rev_id
    }

    #[test]
    fn test_the_most_recent_shared_documents_are_active_and_read_first() {
        let docs = Docs::new();
        let mut entries: Vec<IndexEntry> = (0..MAX_ACTIVE + 2)
            .map(|i| docs.entry(&format!("shared{i}"), i, true))
            .collect();
        entries.push(docs.entry("local", 99, false));
        let gone = docs.entry("gone", 98, true);
        std::fs::remove_file(&gone.path).unwrap();
        entries.push(gone);
        entries.push(IndexEntry {
            path: "/nowhere/old.md".into(),
            local_id: "old".into(),
            ..docs.entry("local", 0, false)
        });
        docs.load(&entries);

        let summaries = docs.catalog.summaries();
        assert_eq!(summaries.len(), entries.len(), "every entry is listed");
        assert_eq!(summaries[0].id.as_str(), "local", "newest first");
        for doc in &summaries {
            let is_read = doc.unresolved_comment_count.is_some();
            assert_eq!(is_read, doc.is_active(), "{doc:?}");
        }
        assert_eq!(docs.get("shared2").state, DocumentLifecycleState::Active);
        assert_eq!(docs.get("shared1").state, DocumentLifecycleState::Cold);
        assert_eq!(docs.get("local").state, DocumentLifecycleState::Cold);
        assert_eq!(docs.get("local").title, "local.md", "not read yet");
        assert_eq!(docs.get("gone").state, DocumentLifecycleState::Missing);
        let old = summaries.iter().find(|d| d.path == "/nowhere/old.md");
        assert_eq!(old.unwrap().state, DocumentLifecycleState::Missing);
        let shown = docs.get("shared2").remote_url.unwrap();
        assert_eq!(shown, "https://vso.example", "without credentials");
        assert_eq!(
            docs.catalog.totals(),
            Totals {
                documents: MAX_ACTIVE + 5,
                active: MAX_ACTIVE,
                unread: 3
            }
        );
    }

    #[test]
    fn test_using_a_document_makes_it_active_in_place_of_another() {
        let docs = Docs::new();
        let mut entries: Vec<IndexEntry> = (0..=MAX_ACTIVE)
            .map(|i| docs.entry(&format!("doc{i}"), i + 1, true))
            .collect();
        docs.load(&entries);
        assert!(!docs.get("doc0").is_active());

        let mut events = docs.catalog.subscribe();
        entries[0].last_seen = at_day(99);
        docs.load(&entries);
        assert!(docs.get("doc0").is_active());
        assert!(docs.get("doc0").dirty.is_none(), "no revision to compare");
        assert_eq!(docs.get("doc0").unresolved_comment_count, Some(0));
        let mut states = HashMap::new();
        while let Ok(event) = events.try_recv() {
            let doc = event.document.unwrap();
            states.insert(doc.id.to_string(), doc.state);
        }
        assert_eq!(states.len(), 2, "{states:?}");
        assert_eq!(states["doc0"], DocumentLifecycleState::Active);
        assert_eq!(states["doc1"], DocumentLifecycleState::Cold);
    }

    #[test]
    fn test_pinned_documents_come_on_top_of_the_limit_and_excluded_ones_never_count() {
        let docs = Docs::new();
        let mut entries: Vec<IndexEntry> = ["old", "older", "new", "newest"]
            .iter()
            .zip([2, 1, 3, 4])
            .map(|(id, day)| docs.entry(id, day, true))
            .collect();
        entries[3].excluded = true;
        // As the index has it.
        entries[1].path = crate::index::canonical_entry_path(&entries[1].path);
        let config = crate::cli::UserDaemonConfig {
            max_active_sync: Some(1),
            pinned: Some(vec![entries[1].path.clone(), "relative.md".into()]),
        };
        docs.catalog.limits.lock().unwrap().1 = Limits::new(&config);
        docs.load(&entries);
        let state = |id: &str| docs.get(id).state;
        let older = docs.get("older");
        assert!(older.pinned_by_config && !older.pinned);
        assert!(!docs.get("old").pinned_by_config);
        assert_eq!(state("newest"), DocumentLifecycleState::Excluded);
        assert_eq!(state("new"), DocumentLifecycleState::Active);
        assert_eq!(state("older"), DocumentLifecycleState::Active);
        assert_eq!(state("old"), DocumentLifecycleState::Cold);
        let mut syncable: Vec<String> = docs.catalog.syncable().into_iter().map(|d| d.id).collect();
        syncable.sort();
        assert_eq!(syncable, ["new", "old", "older"]);

        // Opening one counts as using it. Including one again brings it back.
        entries[0].last_opened = Some(at_day(5));
        docs.load(&entries);
        assert_eq!(docs.get("old").state, DocumentLifecycleState::Active);
        entries[3].excluded = false;
        entries[3].last_seen = at_day(6);
        docs.load(&entries);
        assert_eq!(docs.get("newest").state, DocumentLifecycleState::Active);

        // A change of the config is announced, also where the state stays.
        let mut events = docs.catalog.subscribe();
        entries[1].pinned = true;
        docs.load(&entries);
        docs.catalog.limits.lock().unwrap().1.pinned.clear();
        docs.load(&entries);
        let changes: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(changes
            .iter()
            .all(|e| e.document_id == Some("older".into())));
        let changes = changes.into_iter().map(|e| e.document.unwrap());
        let pins: Vec<_> = changes.map(|d| (d.pinned, d.pinned_by_config)).collect();
        assert_eq!(pins, [(true, true), (true, false)]);
        assert_eq!(state("older"), DocumentLifecycleState::Active);
    }

    #[test]
    fn test_a_token_in_the_url_of_a_remote_is_not_shown() {
        let docs = Docs::new();
        let entry = docs.entry("doc", 1, true);
        let store = docs.store("doc");
        let mut config = store.read_config().unwrap();
        let origin = config.remotes.get_mut("origin").unwrap();
        origin.url = "https://me:secret@vso.example/?token=secret#secret".into();
        store.write_config(&config).unwrap();
        docs.load(&[entry]);
        let shown = docs.get("doc").remote_url.unwrap();
        assert_eq!(shown, "https://vso.example/?…");
    }

    #[test]
    fn test_a_document_can_be_pinned_and_archived_in_the_index() {
        let docs = Docs::new();
        let mut entries = vec![docs.entry("old", 1, true), docs.entry("new", 2, true)];
        for entry in &entries {
            comment(&docs.store(&entry.slug), &entry.slug, 1, "active", None);
        }
        docs.catalog.set_max_active(1);
        docs.load(&entries);
        let mut events = docs.catalog.subscribe();
        entries[0].pinned = true;
        docs.load(&entries);
        assert!(docs.get("old").is_active() && docs.get("old").pinned);
        assert!(docs.get("new").is_active(), "doesn't count to the limit");

        entries[0].archived = true;
        docs.load(&entries);
        assert_eq!(docs.get("old").state, DocumentLifecycleState::Archived);
        let syncable = docs.catalog.syncable();
        assert_eq!(syncable.len(), 1);
        assert_eq!(syncable[0].id, "new");
        let open = docs.catalog.recent_activity(9, true);
        assert_eq!(open.len(), 1, "{open:?}");
        let changes = std::iter::from_fn(|| events.try_recv().ok());
        let of_old = changes.filter(|e| e.document_id == Some("old".into()));
        let last = of_old.last().unwrap().document.unwrap();
        assert!(last.pinned && last.is_archived());

        entries[0].archived = false;
        docs.load(&entries);
        assert!(docs.get("old").is_active(), "still pinned");
    }

    #[test]
    fn test_only_documents_whose_remote_may_be_contacted_are_synced() {
        let docs = Docs::new();
        let mut entry = docs.entry("doc", 1, true);
        let entries = std::slice::from_ref(&entry);
        docs.catalog.update_index(entries, &Consents::default());
        let doc = docs.get("doc");
        assert_eq!(doc.upload, Some(UploadState::UnknownRemote));
        assert_eq!(doc.state, DocumentLifecycleState::Cold);
        assert!(docs.catalog.syncable().is_empty());
        let held = docs.catalog.held();
        assert!(!held[0].is_known_remote);

        docs.load(entries);
        assert_eq!(docs.get("doc").upload, Some(UploadState::Allowed));
        assert_eq!(docs.catalog.syncable().len(), 1);
        assert!(docs.catalog.held().is_empty());

        // A missing document is still an excluded one.
        std::fs::remove_file(&entry.path).unwrap();
        entry.excluded = true;
        docs.load(&[entry]);
        let doc = docs.get("doc");
        assert_eq!(doc.state, DocumentLifecycleState::Missing);
        assert!(doc.is_excluded());
    }

    #[test]
    fn test_details_count_open_threads_and_pending_suggestions() {
        let docs = Docs::new();
        let store = docs.store("doc");
        let first = commit(&store, vec![], "# Plan\n", 1);
        let head = commit(&store, vec![first.clone()], "# Plan B\n", 2);
        comment(&store, "open", 3, "active", None);
        comment(&store, "reply", 4, "active", Some("open"));
        comment(&store, "done", 5, "resolved", None);
        comment(&store, "late", 6, "active", Some("done"));
        comment(&store, "deleted", 7, "deleted", None);
        suggestion(&store, "s1", 8, "pending");
        suggestion(&store, "s2", 9, "accepted");
        docs.load(&[docs.entry("doc", 0, true)]);

        let doc = docs.get("doc");
        assert_eq!(doc.title, "Plan B");
        assert_eq!(doc.head.as_ref(), Some(&head));
        assert_eq!(doc.dirty, Some(false));
        assert_eq!(doc.unresolved_comment_count, Some(1));
        assert_eq!(doc.pending_suggestion_count, Some(1));
        assert_eq!(doc.last_activity_at, Some(at_day(9)));

        let ids = |open_only| -> Vec<String> {
            let items = docs.catalog.recent_activity(50, open_only);
            let id = |item: &ActivityItem| match item {
                ActivityItem::Comment(c) => c.id.to_string(),
                ActivityItem::Suggestion(s) => s.id.to_string(),
                ActivityItem::Revision(r) => r.id.to_string(),
            };
            items.iter().map(id).collect()
        };
        let all = ["s2", "s1", "late", "done", "reply", "open", &head, &first];
        assert_eq!(ids(false), all);
        assert_eq!(ids(true), ["s1", "reply", "open"]);
        assert_eq!(docs.catalog.recent_activity(2, false).len(), 2);

        // Edited without a commit, and with one file damaged.
        store.overwrite_working_copy("# Plan C\n").unwrap();
        store.append_comment("not json").unwrap();
        docs.load(&[docs.entry("doc", 0, true)]);
        let doc = docs.get("doc");
        assert_eq!((doc.title.as_str(), doc.dirty), ("Plan C", Some(true)));
        assert_eq!(doc.unresolved_comment_count, None);
    }

    #[test]
    fn test_activity_names_the_agent_and_who_it_acted_for() {
        // (registry name, agent, author of the comment, which has an inline
        // name, and of the revision, which doesn't)
        for (name, agent, on_comment, on_revision) in [
            (
                "Alice",
                Some("claude"),
                "claude for Alice",
                "claude for Alice",
            ),
            (
                "",
                Some("claude"),
                "claude for Ada",
                "claude for alice@example.com",
            ),
            ("Alice", None, "Alice", "Alice"),
            ("", None, "Ada", "c1"),
        ] {
            let docs = Docs::new();
            let store = docs.store("doc");
            store
                .append_contributor(&Contributor {
                    id: "c1".into(),
                    name: name.into(),
                    email: "alice@example.com".into(),
                    agent: agent.map(str::to_string),
                })
                .unwrap();
            commit(&store, vec![], "# Plan\n", 1);
            comment(&store, "c", 2, "active", None);
            docs.load(&[docs.entry("doc", 0, true)]);

            let authors: Vec<String> = docs
                .catalog
                .recent_activity(50, false)
                .into_iter()
                .map(|item| match item {
                    ActivityItem::Comment(c) => c.author,
                    ActivityItem::Suggestion(s) => s.author,
                    ActivityItem::Revision(r) => r.author,
                })
                .collect();
            assert_eq!(authors, [on_comment, on_revision], "{name:?} {agent:?}");
        }
    }

    #[test]
    fn test_old_open_items_are_kept_among_many_newer_ones() {
        let docs = Docs::new();
        let store = docs.store("doc");
        comment(&store, "open", 0, "active", None);
        for i in 1..=MAX_ACTIVITY + 5 {
            comment(&store, &format!("c{i}"), i, "resolved", None);
        }
        docs.load(&[docs.entry("doc", 0, true)]);
        let all = docs.catalog.recent_activity(500, false);
        assert_eq!(all.len(), MAX_ACTIVITY + 1);
        assert_eq!(docs.catalog.recent_activity(500, true).len(), 1);

        // Only the new one is reported, not one that comes into view.
        let mut events = docs.catalog.subscribe();
        comment(&store, "new", 90, "active", None);
        docs.catalog.read("doc");
        let activity = events.try_recv().unwrap().activity;
        assert_eq!(activity.len(), 1, "{activity:?}");
    }

    #[test]
    fn test_an_older_read_does_not_replace_a_newer_one() {
        let docs = Docs::new();
        let store = docs.store("doc");
        docs.load(&[docs.entry("doc", 0, true)]);
        let (started, stamp) = (
            docs.catalog.reads.fetch_add(1, Ordering::Relaxed),
            Stamp::of(&store),
        );
        let old = Details::read(&store, &mut LOCK_TIMEOUT.clone()).unwrap();
        comment(&store, "c", 1, "active", None);
        docs.catalog.read("doc");
        docs.catalog.set_details("doc", started, stamp, old);
        assert_eq!(docs.get("doc").unresolved_comment_count, Some(1));
    }

    #[test]
    fn test_items_coming_into_view_are_not_new_activity() {
        let docs = Docs::new();
        let store = docs.store("doc");
        comment(&store, "open", 0, "active", None);
        for i in 1..=MAX_ACTIVITY + 5 {
            comment(&store, &format!("c{i}"), i, "resolved", None);
        }
        docs.load(&[docs.entry("doc", 0, true)]);
        let mut events = docs.catalog.subscribe();
        let newest = MAX_ACTIVITY + 5;
        comment(&store, &format!("c{newest}"), newest, "deleted", None);
        docs.catalog.read("doc");
        while let Ok(event) = events.try_recv() {
            assert!(event.activity.is_empty(), "{:?}", event.activity);
        }
    }

    #[test]
    fn test_a_new_open_item_is_reported_however_old_it_is() {
        let docs = Docs::new();
        let store = docs.store("doc");
        for i in 1..=MAX_ACTIVITY + 5 {
            comment(&store, &format!("c{i}"), i, "resolved", None);
        }
        docs.load(&[docs.entry("doc", 0, true)]);
        let mut events = docs.catalog.subscribe();
        comment(&store, "backdated", 0, "active", None);
        docs.catalog.read("doc");
        let activity = events.try_recv().unwrap().activity;
        assert!(
            matches!(&activity[..], [ActivityItem::Comment(c)] if c.id.as_str() == "backdated"),
            "{activity:?}"
        );
    }

    #[test]
    fn test_deleting_an_item_sends_an_event() {
        let docs = Docs::new();
        let store = docs.store("doc");
        comment(&store, "old", 1, "resolved", None);
        comment(&store, "new", 2, "resolved", None);
        docs.load(&[docs.entry("doc", 0, true)]);
        let mut events = docs.catalog.subscribe();
        comment(&store, "old", 1, "deleted", None);
        docs.catalog.read("doc");
        let event = events.try_recv().unwrap();
        assert_eq!(event.kind, DaemonEventType::DocumentUpdated);
        assert!(event.activity.is_empty());
        docs.catalog.read("doc");
        assert!(events.try_recv().is_err(), "nothing changed");
    }

    #[test]
    fn test_using_a_document_sends_an_event_for_the_new_order() {
        let docs = Docs::new();
        let mut entries = [docs.entry("a", 1, false), docs.entry("b", 2, false)];
        docs.load(&entries);
        let mut events = docs.catalog.subscribe();
        entries[0].last_seen = at_day(3);
        docs.load(&entries);
        let doc = events.try_recv().unwrap().document.unwrap();
        assert_eq!((doc.id.as_str(), doc.last_used_at), ("a", Some(at_day(3))));
        assert!(events.try_recv().is_err(), "only the one used");
        assert_eq!(docs.catalog.summaries()[0].id.as_str(), "a");
    }

    #[test]
    fn test_a_remote_only_in_the_config_makes_a_document_active_at_once() {
        let docs = Docs::new();
        let mut events = docs.catalog.subscribe();
        let mut entry = docs.entry("doc", 1, true);
        entry.remote_url = None;
        docs.load(&[entry]);
        let added = events.try_recv().unwrap().document.unwrap();
        assert!(added.is_active());
        assert_eq!(docs.get("doc").unresolved_comment_count, Some(0));
    }

    /// Some tools keep a file's time, and an edit can keep its size.
    #[test]
    fn test_a_config_edit_that_keeps_time_and_size_is_noticed() {
        let docs = Docs::new();
        let entries = [docs.entry("doc", 1, true)];
        let store = docs.store("doc");
        store.set_excluded(false).unwrap();
        docs.load(&entries);
        assert!(docs.get("doc").is_active());
        let ids = HashSet::from(["doc".to_string()]);
        assert!(!docs.catalog.is_config_changed(&ids));

        let path = store.verso_dir().join("config.toml");
        let stamp = Stamp::of(&store);
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let config = std::fs::read_to_string(&path).unwrap();
        let edited = config.replace("excluded = false", "excluded = true ");
        assert_ne!(edited, config);
        std::fs::write(&path, edited).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(modified).unwrap();
        assert_eq!(Stamp::of(&store), stamp);

        assert!(docs.catalog.is_config_changed(&ids));
        docs.load(&entries);
        assert_eq!(docs.get("doc").state, DocumentLifecycleState::Excluded);
        assert!(docs.catalog.syncable().is_empty());
        assert!(!docs.catalog.is_config_changed(&ids));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_a_document_that_comes_back_can_be_opened_at_once() {
        let docs = Docs::new();
        let entries = [docs.entry("doc", 1, false)];
        let (dir, away) = (docs.store("doc").verso_dir(), docs.dir.path().join("away"));
        std::fs::rename(&dir, &away).unwrap();
        docs.load(&entries);
        assert_eq!(docs.get("doc").state, DocumentLifecycleState::Missing);
        assert!(docs.catalog.registry.follow("doc").is_err());
        std::fs::rename(&away, &dir).unwrap();
        docs.load(&entries);
        assert_eq!(docs.get("doc").state, DocumentLifecycleState::Cold);
        assert!(docs.catalog.registry.follow("doc").is_ok());
    }

    #[test]
    fn test_many_locked_documents_do_not_add_up() {
        let docs = Docs::new();
        let mut entries = Vec::new();
        let mut locks = Vec::new();
        for i in 0..20 {
            entries.push(docs.entry(&format!("doc{i}"), i, true));
            let lock = std::fs::File::open(docs.store(&format!("doc{i}")).lock_path()).unwrap();
            lock.lock().unwrap();
            locks.push(lock);
        }
        LOCK_WAITS.take();
        docs.load(&entries);
        // The first uses up what there is for all of them.
        let waits = LOCK_WAITS.take();
        assert!(waits.len() >= 20, "{waits:?}");
        assert_eq!(waits.iter().sum::<Duration>(), LOCK_TIMEOUT, "{waits:?}");
        assert_eq!(docs.catalog.locked.lock().unwrap().len(), 20);
    }

    #[test]
    fn test_times_in_the_future_do_not_make_a_document_recent() {
        let docs = Docs::new();
        comment(&docs.store("wrong"), "c", 40_000, "active", None);
        docs.load(&[docs.entry("wrong", 1, true), docs.entry("right", 2, true)]);
        assert_eq!(docs.catalog.summaries()[0].id.as_str(), "right");
    }

    #[test]
    fn test_a_locked_document_does_not_hold_up_the_others() {
        let docs = Docs::new();
        let store = docs.store("stuck");
        let entries = [docs.entry("stuck", 1, true), docs.entry("free", 2, true)];
        docs.load(&entries);

        // Locked through another open file, as another process would.
        let lock = std::fs::File::open(store.lock_path()).unwrap();
        lock.lock().unwrap();
        for id in ["stuck", "free"] {
            std::fs::write(docs.store(id).working_copy_path(), "# Changed\n").unwrap();
        }
        let started = Instant::now();
        docs.load(&entries);
        assert!(started.elapsed() < FULL_LOCK_WAIT);
        assert_eq!(docs.get("free").title, "Changed");
        assert_eq!(docs.get("stuck").title, "stuck", "as last read");
        assert!(docs.catalog.locked.lock().unwrap().contains("stuck"));

        drop(lock);
        docs.catalog.read("stuck");
        assert_eq!(docs.get("stuck").title, "Changed");
        assert!(docs.catalog.locked.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn test_a_lock_file_that_is_not_writable_is_not_waited_for_long() {
        use std::os::unix::fs::PermissionsExt;
        let docs = Docs::new();
        let store = docs.store("doc");
        drop(store.lock().unwrap());
        std::fs::set_permissions(store.lock_path(), PermissionsExt::from_mode(0o444)).unwrap();
        let lock = std::fs::File::open(store.lock_path()).unwrap();
        lock.lock().unwrap();
        let started = Instant::now();
        let read = || Details::read(&store, &mut LOCK_TIMEOUT.clone());
        assert!(read().is_err_and(|e| is_held(&e)));
        assert!(started.elapsed() < FULL_LOCK_WAIT);
        drop(lock);
        assert_eq!(read().unwrap().title.unwrap(), "doc");
    }

    #[test]
    fn test_index_changes_send_events() {
        let docs = Docs::new();
        let mut events = docs.catalog.subscribe();
        let mut next = || {
            let event = events.try_recv().unwrap();
            (event.kind, event.document.map(|d| d.state))
        };
        use DaemonEventType::*;
        use DocumentLifecycleState::*;

        let entry = docs.entry("doc", 0, false);
        let path = entry.path.clone();
        let entries = [entry];
        docs.load(&entries);
        assert_eq!(next(), (DocumentAdded, Some(Cold)));
        std::fs::remove_file(&path).unwrap();
        docs.load(&entries);
        assert_eq!(next(), (DocumentUpdated, Some(Missing)));
        std::fs::write(&path, "# Back\n").unwrap();
        docs.load(&entries);
        assert_eq!(next(), (DocumentUpdated, Some(Cold)));
        docs.load(&entries);
        docs.load(&[]);
        assert_eq!(next(), (DocumentRemoved, None), "nothing in between");
        assert!(events.try_recv().is_err());
    }

    /// If they did, the daemon would never stop reading.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_the_daemons_reads_do_not_set_off_its_own_watch() {
        async fn signalled(changed: &mut tokio::sync::mpsc::Receiver<()>, wait: Duration) -> bool {
            matches!(
                tokio::time::timeout(wait, changed.recv()).await,
                Ok(Some(()))
            )
        }
        let tmp = tempfile::tempdir().unwrap();
        let mut monitor = state::Monitor::default();
        monitor.check(tmp.path()).unwrap();
        let (_watcher, mut changed) = watch_index(tmp.path()).unwrap();
        let quiet = Duration::from_millis(500);
        // The OS may still report the database's creation.
        while signalled(&mut changed, quiet).await {}

        for _ in 0..5 {
            let (_, conn) = monitor.check(tmp.path()).unwrap();
            let count = conn.query_row("SELECT count(*) FROM documents", [], |r| r.get(0));
            assert_eq!(count, Ok(0i64));
        }
        assert!(!signalled(&mut changed, quiet).await);

        let write = "INSERT INTO documents (local_id, path, slug, last_seen) VALUES (1, 2, 3, 4)";
        let conn = state::open(tmp.path()).unwrap();
        conn.execute(write, []).unwrap();
        // As when the process that wrote it exits.
        drop(conn);
        assert!(signalled(&mut changed, crate::serve::ARRIVES).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cold_documents_are_read_in_the_background() {
        let docs = Docs::new();
        let entries: Vec<IndexEntry> = (0..5)
            .map(|i| docs.entry(&format!("cold{i}"), i, false))
            .collect();
        for i in 0..5 {
            comment(&docs.store(&format!("cold{i}")), "c", 1, "active", None);
        }
        docs.load(&entries);
        assert_eq!(docs.catalog.totals().unread, 5, "loading doesn't wait");

        let mut events = docs.catalog.subscribe();
        let reading = tokio::spawn(docs.catalog.clone().read_in_background());
        for _ in 0..5 {
            let event = tokio::time::timeout(crate::serve::ARRIVES, events.recv());
            let event = event.await.unwrap().unwrap();
            let doc = event.document.unwrap();
            assert_eq!(doc.unresolved_comment_count, Some(1));
            assert_eq!(doc.state, DocumentLifecycleState::Cold);
            assert!(event.activity.is_empty(), "nothing is new");
        }
        reading.abort();
        assert_eq!(docs.catalog.totals().unread, 0);
    }
}
